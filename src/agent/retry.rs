use super::AgentError;
use crate::llm::{DeltaAggregator, LlmClient, LlmError, Message, StreamDelta, Tool};
use futures_util::StreamExt;
use std::{error::Error, time::Duration};

pub fn is_retryable(err: &LlmError) -> bool {
    match err {
        LlmError::Http(http) => {
            if http.is_timeout() || http.is_body() {
                return true;
            }
            let mut cause = http.source();
            while let Some(error) = cause {
                if let Some(io) = error.downcast_ref::<std::io::Error>() {
                    use std::io::ErrorKind::*;
                    return matches!(
                        io.kind(),
                        ConnectionRefused
                            | ConnectionReset
                            | ConnectionAborted
                            | UnexpectedEof
                            | TimedOut
                            | BrokenPipe
                            | NotConnected
                    );
                }
                cause = error.source();
            }
            false
        }
        LlmError::UnexpectedEof => true,
        LlmError::Api { status, .. } => *status == 429 || (500..600).contains(status),
        _ => false,
    }
}

fn delay(error: &LlmError, attempt: usize) -> Result<Duration, AgentError> {
    if let LlmError::Api {
        retry_after: Some(value),
        ..
    } = error
    {
        let raw = value.trim();
        let wait = if !raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit()) {
            Some(Duration::from_secs(raw.parse().unwrap_or(u64::MAX)))
        } else {
            jiff::fmt::rfc2822::parse(raw).ok().map(|when| {
                std::time::SystemTime::from(when.timestamp())
                    .duration_since(std::time::SystemTime::now())
                    .unwrap_or_default()
            })
        };
        if let Some(wait) = wait {
            if wait > Duration::from_secs(60) {
                return Err(AgentError::RetryAfterTooLong {
                    value: raw.to_owned(),
                });
            }
            return Ok(wait);
        }
    }
    let jitter = (uuid::Uuid::new_v4().as_u128() % 500) as u64;
    Ok(Duration::from_millis((1000 << attempt.min(5)) + jitter))
}

/// Replace the interrupted attempt when the next attempt produces output.
/// Tool-call fragments are never replayed and no tool runs before a complete response.
pub(super) async fn receive(
    llm: &LlmClient,
    messages: &[Message],
    tools: Option<&[Tool]>,
    retries: usize,
    mut on_attempt: impl FnMut(usize) -> Result<(), AgentError>,
    mut on_delta: impl FnMut(&StreamDelta, usize) -> Result<(), AgentError>,
) -> Result<Message, AgentError> {
    let mut displayed: usize = 0;
    let mut attempt = 0;
    loop {
        on_attempt(attempt + 1)?;
        let mut saw_tool = false;
        let result: Result<Message, AgentError> = async {
            let mut stream = llm.chat_stream(messages, tools).await?;
            let mut aggregate = DeltaAggregator::default();
            let mut rewind = displayed;
            while let Some(delta) = stream.next().await {
                let delta = delta?;
                saw_tool |= !delta.tool_calls.is_empty();
                aggregate.push(&delta);
                if saw_tool || delta.content.as_ref().is_some_and(|s| !s.is_empty()) {
                    on_delta(&delta, rewind)?;
                    displayed = displayed.saturating_sub(rewind)
                        + delta.content.as_ref().map_or(0, String::len);
                    rewind = 0;
                } else {
                    on_delta(&delta, 0)?;
                }
            }
            if rewind > 0 {
                on_delta(&StreamDelta::default(), rewind)?;
            }
            Ok(aggregate.into_message())
        }
        .await;
        match result {
            Err(AgentError::Llm(ref error))
                if !saw_tool && attempt < retries && is_retryable(error) =>
            {
                tokio::time::sleep(delay(error, attempt)?).await;
                attempt += 1;
            }
            result => return result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn truncated_stream_retries_without_duplicate_text() {
        use crate::test_support::{MockLlm, stream};
        let delta = serde_json::json!({"content":"开始"});
        let (code, partial) = stream(delta);
        let response = (code, partial.replace("data: [DONE]", ""));
        let mock = MockLlm::start(vec![
            response,
            stream(serde_json::json!({"content":"替代答案"})),
        ])
        .await;
        let mut displayed = String::new();
        let mut attempts = Vec::new();
        let reply = receive(
            &mock.client,
            &[Message::user("test")],
            None,
            1,
            |attempt| {
                attempts.push(attempt);
                Ok(())
            },
            |delta, rewind| {
                displayed.truncate(displayed.len() - rewind);
                if let Some(text) = &delta.content {
                    displayed.push_str(text);
                }
                Ok(())
            },
        )
        .await
        .unwrap();
        assert_eq!(attempts, [1, 2]);
        assert_eq!(displayed, "替代答案");
        assert_eq!(reply.content.as_deref(), Some(displayed.as_str()));
    }

    #[test]
    fn rate_limit_honors_server_delay() {
        let err = LlmError::Api {
            status: 429,
            body: String::new(),
            retry_after: Some("19".into()),
        };
        assert_eq!(delay(&err, 0).unwrap(), Duration::from_secs(19));
    }

    #[test]
    fn retry_after_rejects_excessive_seconds_and_http_dates() {
        for value in [
            "3600",
            "184467440737095516160",
            "Fri, 01 Jan 2100 00:00:00 GMT",
        ] {
            let error = LlmError::Api {
                status: 503,
                body: String::new(),
                retry_after: Some(value.into()),
            };
            assert!(delay(&error, 0).unwrap_err().to_string().contains(value));
        }
    }

    #[test]
    fn retryable_classification() {
        assert!(is_retryable(&LlmError::Api {
            status: 429,
            retry_after: None,
            body: String::new()
        }));
        assert!(is_retryable(&LlmError::Api {
            status: 503,
            retry_after: None,
            body: String::new()
        }));
        assert!(!is_retryable(&LlmError::Api {
            status: 400,
            retry_after: None,
            body: String::new()
        }));
        assert!(!is_retryable(&LlmError::EmptyResponse));
    }

    #[test]
    fn backoff_grows_exponentially() {
        let delays: Vec<_> = (0..3)
            .map(|i| delay(&LlmError::UnexpectedEof, i).unwrap())
            .collect();
        assert_eq!(delays.len(), 3);
        assert!(
            delays[0] >= Duration::from_millis(1000) && delays[0] < Duration::from_millis(1500)
        );
        assert!(
            delays[1] >= Duration::from_millis(2000) && delays[1] < Duration::from_millis(2500)
        );
        assert!(
            delays[2] >= Duration::from_millis(4000) && delays[2] < Duration::from_millis(4500)
        );
    }
}
