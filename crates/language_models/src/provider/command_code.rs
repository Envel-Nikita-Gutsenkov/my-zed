use std::sync::Arc;

use futures::future::BoxFuture;
use http_client::{AsyncBody, HttpClient, http};
use language_model::{LanguageModelRequest, Role};
use sha2::{Digest as _, Sha256};

pub(crate) const SESSION_HEADER_NAME: &str = "commandcode-session-id";
const MAX_SESSION_ID_LENGTH: usize = 256;
const MAX_FALLBACK_ID_HEX_LENGTH: usize = 32;

pub(crate) fn is_command_code_provider(provider_name: &str, api_url: &str) -> bool {
    let normalized_name: String = provider_name
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .map(|character| character.to_ascii_lowercase())
        .collect();
    normalized_name.contains("commandcode")
        || api_url.to_ascii_lowercase().contains("commandcode.ai")
}

pub(crate) fn session_id_for_request(request: &LanguageModelRequest) -> String {
    if let Some(thread_id) = request.thread_id.as_deref() {
        if is_valid_session_id(thread_id) {
            return thread_id.to_string();
        }
        if !thread_id.is_empty() {
            return hashed_session_id(thread_id.as_bytes());
        }
    }

    // Without a thread id, derive a stable id from the opening user message so
    // requests in one conversation still share a session.
    let seed = request
        .messages
        .iter()
        .find(|message| message.role == Role::User)
        .map(|message| {
            let text = message.string_contents();
            if text.is_empty() {
                format!("{:?}", message.content)
            } else {
                text
            }
        })
        .unwrap_or_else(|| format!("{:?}", request.messages));
    hashed_session_id(seed.as_bytes())
}

fn is_valid_session_id(candidate: &str) -> bool {
    !candidate.trim().is_empty()
        && candidate.len() <= MAX_SESSION_ID_LENGTH
        && candidate.bytes().all(|byte| (0x20..=0x7e).contains(&byte))
}

fn hashed_session_id(seed: &[u8]) -> String {
    let digest = Sha256::digest(seed);
    let mut session_id = String::with_capacity(MAX_FALLBACK_ID_HEX_LENGTH);
    const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";
    for byte in digest.iter().take(MAX_FALLBACK_ID_HEX_LENGTH / 2) {
        session_id.push(HEX_DIGITS[(byte >> 4) as usize] as char);
        session_id.push(HEX_DIGITS[(byte & 0x0f) as usize] as char);
    }
    session_id
}

pub(crate) fn http_client_for_session(
    inner: Arc<dyn HttpClient>,
    provider_name: &str,
    api_url: &str,
    session_id: &str,
) -> Arc<dyn HttpClient> {
    if !is_command_code_provider(provider_name, api_url) {
        return inner;
    }

    let value = if is_valid_session_id(session_id) {
        http::HeaderValue::from_str(session_id)
            .unwrap_or_else(|_| fallback_header_value(session_id.as_bytes()))
    } else {
        fallback_header_value(session_id.as_bytes())
    };

    Arc::new(InjectHeaderClient {
        inner,
        name: http::HeaderName::from_static(SESSION_HEADER_NAME),
        value,
    })
}

fn fallback_header_value(seed: &[u8]) -> http::HeaderValue {
    let header_value = hashed_session_id(seed);
    match http::HeaderValue::from_str(&header_value) {
        Ok(value) => value,
        Err(_) => http::HeaderValue::from_static("00000000000000000000000000000000"),
    }
}

struct InjectHeaderClient {
    inner: Arc<dyn HttpClient>,
    name: http::HeaderName,
    value: http::HeaderValue,
}

impl HttpClient for InjectHeaderClient {
    fn user_agent(&self) -> Option<&http::HeaderValue> {
        self.inner.user_agent()
    }

    fn proxy(&self) -> Option<&http_client::Url> {
        self.inner.proxy()
    }

    fn send(
        &self,
        mut req: http::Request<AsyncBody>,
    ) -> BoxFuture<'static, anyhow::Result<http::Response<AsyncBody>>> {
        req.headers_mut()
            .insert(self.name.clone(), self.value.clone());
        self.inner.send(req)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use language_model::{LanguageModelRequestMessage, MessageContent};
    use parking_lot::Mutex;

    fn request_with_message(thread_id: Option<&str>, text: &str) -> LanguageModelRequest {
        LanguageModelRequest {
            thread_id: thread_id.map(str::to_string),
            messages: vec![LanguageModelRequestMessage {
                role: Role::User,
                content: vec![MessageContent::Text(text.to_string())],
                cache: false,
                reasoning_details: None,
            }],
            ..Default::default()
        }
    }

    #[test]
    fn detects_command_code_provider_by_name_or_url() {
        assert!(is_command_code_provider(
            "Command Code",
            "https://api.example.com/v1"
        ));
        assert!(is_command_code_provider(
            "CommandCode",
            "https://api.example.com/v1"
        ));
        assert!(is_command_code_provider(
            "Custom",
            "https://api.commandcode.ai/provider/v1"
        ));
        assert!(!is_command_code_provider(
            "OpenAI",
            "https://api.openai.com/v1"
        ));
        assert!(!is_command_code_provider(
            "OpenCode",
            "https://opencode.ai/zen/v1"
        ));
    }

    #[test]
    fn session_id_uses_valid_thread_id() {
        let request = request_with_message(Some("thread-123"), "Hello");
        assert_eq!(session_id_for_request(&request), "thread-123");
    }

    #[test]
    fn session_id_falls_back_for_missing_or_invalid_thread_id() {
        let request = request_with_message(None, "Hello");
        let session_id = session_id_for_request(&request);
        assert_eq!(session_id.len(), MAX_FALLBACK_ID_HEX_LENGTH);
        assert!(is_valid_session_id(&session_id));

        let empty_thread_id = request_with_message(Some(""), "Hello");
        assert_eq!(session_id_for_request(&empty_thread_id), session_id);

        let too_long_thread_id = request_with_message(Some(&"a".repeat(257)), "Hello");
        let too_long_session_id = session_id_for_request(&too_long_thread_id);
        assert_eq!(too_long_session_id.len(), MAX_FALLBACK_ID_HEX_LENGTH);
        assert!(is_valid_session_id(&too_long_session_id));

        let invalid_thread_id = request_with_message(Some("thread\n123"), "Hello");
        let invalid_session_id = session_id_for_request(&invalid_thread_id);
        assert_eq!(invalid_session_id.len(), MAX_FALLBACK_ID_HEX_LENGTH);
        assert!(is_valid_session_id(&invalid_session_id));
    }

    #[test]
    fn fallback_session_id_is_stable_per_conversation() {
        let first = session_id_for_request(&request_with_message(None, "First question"));
        let repeated = session_id_for_request(&request_with_message(None, "First question"));
        let other = session_id_for_request(&request_with_message(None, "Another question"));

        assert_eq!(first, repeated);
        assert_ne!(first, other);
    }

    #[test]
    fn injects_session_header_for_command_code_provider() {
        let captured_header = Arc::new(Mutex::new(None));
        let inner = http_client::FakeHttpClient::create({
            let captured_header = captured_header.clone();
            move |request| {
                let captured_header = captured_header.clone();
                async move {
                    *captured_header.lock() = request.headers().get(SESSION_HEADER_NAME).cloned();
                    Ok(http_client::Response::builder()
                        .status(200)
                        .body(AsyncBody::default())?)
                }
            }
        });
        let client = http_client_for_session(
            inner,
            "Command Code",
            "https://api.commandcode.ai/provider/v1",
            "thread-123",
        );
        let request = http::Request::builder()
            .method(http::Method::POST)
            .uri("https://api.commandcode.ai/provider/v1/chat/completions")
            .header(SESSION_HEADER_NAME, "stale-session")
            .body(AsyncBody::default())
            .expect("request should build");

        futures::executor::block_on(client.send(request)).expect("request should succeed");

        let header = captured_header
            .lock()
            .clone()
            .expect("request should carry the session header");
        assert_eq!(header, "thread-123");
    }

    #[test]
    fn does_not_inject_session_header_for_other_providers() {
        let captured_header = Arc::new(Mutex::new(None));
        let inner = http_client::FakeHttpClient::create({
            let captured_header = captured_header.clone();
            move |request| {
                let captured_header = captured_header.clone();
                async move {
                    *captured_header.lock() = request.headers().get(SESSION_HEADER_NAME).cloned();
                    Ok(http_client::Response::builder()
                        .status(200)
                        .body(AsyncBody::default())?)
                }
            }
        });
        let client =
            http_client_for_session(inner, "OpenAI", "https://api.openai.com/v1", "thread-123");
        let request = http::Request::builder()
            .method(http::Method::POST)
            .uri("https://api.openai.com/v1/chat/completions")
            .body(AsyncBody::default())
            .expect("request should build");

        futures::executor::block_on(client.send(request)).expect("request should succeed");

        assert!(captured_header.lock().is_none());
    }
}
