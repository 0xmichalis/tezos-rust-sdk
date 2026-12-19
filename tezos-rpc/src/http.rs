use {
    crate::error::Error,
    async_trait::async_trait,
    serde::{de::DeserializeOwned, Serialize},
};

#[async_trait]
pub trait Http {
    fn new(rpc_endpoint: String) -> Self;

    fn change_rpc_endpoint(&mut self, rpc_endpoint: String);

    async fn get<T: DeserializeOwned>(&self, url: &str) -> Result<T, Error>;

    async fn get_with_query<T: DeserializeOwned, Q: Serialize + ?Sized + Sync>(
        &self,
        url: &str,
        query: &Q,
    ) -> Result<T, Error>;

    async fn post<B: Serialize + Sync, T: DeserializeOwned, Q: Serialize + Sync>(
        &self,
        url: &str,
        body: &B,
        query: Option<&Q>,
    ) -> Result<T, Error>;

    async fn patch<B: Serialize + Sync, T: DeserializeOwned>(
        &self,
        url: &str,
        body: Option<&B>,
    ) -> Result<T, Error>;

    async fn delete<B: Serialize + Sync, T: DeserializeOwned>(
        &self,
        url: &str,
        body: Option<&B>,
    ) -> Result<T, Error>;
}

#[cfg(feature = "http")]
pub mod default {
    use crate::models::error::RpcError;

    use super::*;
    use reqwest::{header::CONTENT_TYPE, Client, RequestBuilder, Response, StatusCode};
    use std::time::Duration;

    const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
    /// Public RPC gateways answer 429 or 503 when they rate limit a client or
    /// run out of node capacity, before the request reaches a node. TzKT's
    /// capacity errors come in bursts of a few seconds, so the retries wait
    /// 7.5 s in total before giving up.
    const MAX_RETRIES: u32 = 4;
    const FIRST_RETRY_DELAY: Duration = Duration::from_millis(500);

    async fn read_bounded(mut response: Response) -> Result<Vec<u8>, Error> {
        if response
            .content_length()
            .is_some_and(|length| length > MAX_RESPONSE_BYTES as u64)
        {
            return Err(Error::ResponseTooLarge {
                limit: MAX_RESPONSE_BYTES,
            });
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if body.len() + chunk.len() > MAX_RESPONSE_BYTES {
                return Err(Error::ResponseTooLarge {
                    limit: MAX_RESPONSE_BYTES,
                });
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }

    #[derive(Debug)]
    pub struct HttpClient {
        rpc_endpoint: String,
        client: Client,
        first_retry_delay: Duration,
    }

    impl HttpClient {
        fn url(&self, path: &str) -> String {
            format!("{}{}", self.rpc_endpoint, path)
        }

        /// Sends a read, retrying 429 and 503 with doubling delays.
        async fn send_read(&self, request: RequestBuilder) -> Result<Response, Error> {
            let request = request.build()?;
            let mut delay = self.first_retry_delay;
            for _ in 0..MAX_RETRIES {
                // Requests carry no body or a buffered JSON one, so they clone.
                let attempt = request.try_clone().expect("buffered request body");
                let response = self.client.execute(attempt).await?;
                if !matches!(
                    response.status(),
                    StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE
                ) {
                    return Ok(response);
                }
                tokio::time::sleep(delay).await;
                delay *= 2;
            }
            Ok(self.client.execute(request).await?)
        }

        async fn handle_response<T: DeserializeOwned>(
            &self,
            response: Response,
        ) -> Result<T, Error> {
            if response.status() != 200 {
                let is_json = response
                    .headers()
                    .get(CONTENT_TYPE)
                    .and_then(|value| value.to_str().ok())
                    .is_some_and(|value| {
                        value.split(';').next().is_some_and(|mime| {
                            mime.trim().eq_ignore_ascii_case("application/json")
                        })
                    });
                let body = read_bounded(response).await?;
                if is_json {
                    let errors: Vec<RpcError> = serde_json::from_slice(&body)?;
                    return Err(Error::RpcErrors(errors.into()));
                }
                return Err(Error::RpcErrorPlain {
                    description: String::from_utf8_lossy(&body).into_owned(),
                });
            }

            let body = read_bounded(response).await?;
            Ok(serde_json::from_slice(&body)?)
        }
    }

    #[cfg(test)]
    mod tests {
        use httpmock::prelude::*;
        use serde_json::json;

        use super::*;

        fn client(rpc_endpoint: String) -> HttpClient {
            HttpClient {
                first_retry_delay: Duration::ZERO,
                ..HttpClient::new(rpc_endpoint)
            }
        }

        #[tokio::test]
        async fn retries_rate_limited_and_unavailable_requests() {
            let server = MockServer::start();
            // httpmock serves mocks in creation order, so the error mocks
            // answer first until their call limits run out.
            let limited = server.mock(|when, then| {
                when.method(GET).path("/head");
                then.status(429).up_to_n_times(MAX_RETRIES as usize);
            });
            let head = server.mock(|when, then| {
                when.method(GET).path("/head");
                then.status(200).json_body(json!("BLock"));
            });
            let unavailable = server.mock(|when, then| {
                when.method(POST)
                    .path("/normalized")
                    .json_body(json!({"mode": "x"}));
                then.status(503).up_to_n_times(1);
            });
            let normalized = server.mock(|when, then| {
                when.method(POST)
                    .path("/normalized")
                    .json_body(json!({"mode": "x"}));
                then.status(200).json_body(json!({"int": "1"}));
            });

            let client = client(server.base_url());
            let block: String = client.get("/head").await.unwrap();
            let value: serde_json::Value = client
                .post::<_, _, ()>("/normalized", &json!({"mode": "x"}), None)
                .await
                .unwrap();

            assert_eq!(block, "BLock");
            assert_eq!(value, json!({"int": "1"}));
            limited.assert_calls(MAX_RETRIES as usize);
            head.assert_calls(1);
            unavailable.assert_calls(1);
            normalized.assert_calls(1);
        }

        #[tokio::test]
        async fn returns_the_error_after_the_last_retry() {
            let server = MockServer::start();
            let unavailable = server.mock(|when, then| {
                when.method(GET).path("/unavailable");
                then.status(503)
                    .body(r#"{"error_msg":"Upstream at capacity, retry later"}"#);
            });

            let result = client(server.base_url())
                .get::<serde_json::Value>("/unavailable")
                .await;
            assert!(matches!(
                result,
                Err(Error::RpcErrorPlain { description })
                    if description.contains("Upstream at capacity")
            ));
            unavailable.assert_calls(MAX_RETRIES as usize + 1);
        }

        #[tokio::test]
        async fn does_not_retry_other_errors() {
            let server = MockServer::start();
            let rejected = server.mock(|when, then| {
                when.method(POST).path("/normalized");
                then.status(401);
            });

            let result = client(server.base_url())
                .post::<_, serde_json::Value, ()>("/normalized", &json!({}), None)
                .await;
            assert!(matches!(result, Err(Error::RpcErrorPlain { .. })));
            rejected.assert_calls(1);
        }

        #[tokio::test]
        async fn does_not_resend_injections() {
            let server = MockServer::start();
            let unavailable = server.mock(|when, then| {
                when.method(POST).path("/injection/operation");
                then.status(503)
                    .body(r#"{"error_msg":"Upstream at capacity, retry later"}"#);
            });

            let result = client(server.base_url())
                .post::<_, serde_json::Value, ()>("/injection/operation", &json!("6c00"), None)
                .await;
            assert!(matches!(result, Err(Error::RpcErrorPlain { .. })));
            unavailable.assert_calls(1);
        }

        #[tokio::test]
        async fn returns_request_construction_errors() {
            let client = client("not a url".into());
            assert!(matches!(
                client.get::<serde_json::Value>("/head").await,
                Err(Error::HttpError { .. })
            ));
            assert!(matches!(
                client
                    .post::<_, serde_json::Value, ()>("/normalized", &json!({}), None)
                    .await,
                Err(Error::HttpError { .. })
            ));
        }

        #[tokio::test]
        async fn error_without_content_type_is_returned_instead_of_panicking() {
            let server = MockServer::start();
            server.mock(|when, then| {
                when.method(GET).path("/unavailable");
                then.status(503).body("temporarily unavailable");
            });

            let client = client(server.base_url());
            let result = client.get::<serde_json::Value>("/unavailable").await;
            match result {
                Err(Error::RpcErrorPlain { description }) => {
                    assert_eq!(description, "temporarily unavailable");
                }
                other => panic!("expected plain RPC error, got {other:?}"),
            }
        }

        #[tokio::test]
        async fn json_error_with_charset_is_parsed() {
            let server = MockServer::start();
            server.mock(|when, then| {
                when.method(GET).path("/unavailable");
                then.status(503)
                    .header("content-type", "application/json; charset=utf-8")
                    .body(r#"[{"kind":"temporary","id":"node.unavailable"}]"#);
            });

            let client = client(server.base_url());
            let result = client.get::<serde_json::Value>("/unavailable").await;
            assert!(matches!(result, Err(Error::RpcErrors(_))));
        }

        #[tokio::test]
        async fn oversized_response_body_is_rejected() {
            let server = MockServer::start();
            let oversized = vec![b'a'; MAX_RESPONSE_BYTES + 1];
            server.mock(|when, then| {
                when.method(GET).path("/huge");
                then.status(200)
                    .header("content-type", "application/json")
                    .body(oversized);
            });

            let client = client(server.base_url());
            match client.get::<serde_json::Value>("/huge").await {
                Err(Error::ResponseTooLarge { limit }) => assert_eq!(limit, MAX_RESPONSE_BYTES),
                other => panic!("expected response too large error, got {other:?}"),
            }
        }
    }

    #[cfg(feature = "http")]
    #[async_trait]
    impl Http for HttpClient {
        /// Creates an Http client that will be used to send requests to the specified node.
        fn new(rpc_endpoint: String) -> Self {
            let client = Client::builder()
                .connect_timeout(Duration::from_secs(10))
                .read_timeout(Duration::from_secs(30))
                .timeout(Duration::from_secs(300))
                .build()
                .expect("static client configuration");
            Self {
                rpc_endpoint,
                client,
                first_retry_delay: FIRST_RETRY_DELAY,
            }
        }

        fn change_rpc_endpoint(&mut self, rpc_endpoint: String) {
            self.rpc_endpoint = rpc_endpoint;
        }

        /// Convenience method to make a `GET` request to a URL.
        async fn get<T: DeserializeOwned>(&self, url: &str) -> Result<T, Error> {
            self.handle_response(self.send_read(self.client.get(self.url(url))).await?)
                .await
        }

        /// Convenience method to make a `GET` request with query parameters to a URL.
        async fn get_with_query<T: DeserializeOwned, Q: Serialize + ?Sized + Sync>(
            &self,
            url: &str,
            query: &Q,
        ) -> Result<T, Error> {
            self.handle_response(
                self.send_read(self.client.get(self.url(url)).query(query))
                    .await?,
            )
            .await
        }

        /// Convenience method to make a `POST` request to a URL.
        async fn post<B: Serialize + Sync, T: DeserializeOwned, Q: Serialize + Sync>(
            &self,
            url: &str,
            body: &B,
            query: Option<&Q>,
        ) -> Result<T, Error> {
            let request = self.client.post(self.url(url)).query(&query).json(body);
            // Injections write: a 429 or 503 does not prove the node ignored
            // the operation or block, so only the caller can decide to resend.
            let response = if url.starts_with("/injection/") {
                request.send().await?
            } else {
                self.send_read(request).await?
            };
            self.handle_response(response).await
        }

        /// Convenience method to make a `PATCH` request to a URL.
        async fn patch<B: Serialize + Sync, T: DeserializeOwned>(
            &self,
            url: &str,
            body: Option<&B>,
        ) -> Result<T, Error> {
            let mut req = self.client.patch(self.url(url));

            if let Some(json) = body {
                req = req.json(json);
            }

            self.handle_response(req.send().await?).await
        }

        /// Convenience method to make a `DELETE` request to a URL.
        async fn delete<B: Serialize + Sync, T: DeserializeOwned>(
            &self,
            url: &str,
            body: Option<&B>,
        ) -> Result<T, Error> {
            let mut req = self.client.delete(self.url(url));

            if let Some(json) = body {
                req = req.json(json);
            }

            self.handle_response(req.send().await?).await
        }
    }
}
