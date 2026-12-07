use crate::llm::{LlmClient, LlmError, Message};
use futures_util::{StreamExt, stream};

/// Recent messages kept verbatim through compaction.
pub const KEEP_RECENT: usize = 4;
const MAX_SUMMARY_INPUT_BYTES: usize = 20_000;

/// Replace all but the last KEEP_RECENT messages with an LLM summary.
/// Returns true when compaction happened. Failure keeps history untouched.
pub async fn compact(llm: &LlmClient, history: &mut Vec<Message>) -> Result<bool, LlmError> {
    compact_keeping(llm, history, KEEP_RECENT, llm.context_budget(100)).await
}

pub async fn compact_keeping(
    llm: &LlmClient,
    history: &mut Vec<Message>,
    keep: usize,
    budget: usize,
) -> Result<bool, LlmError> {
    compact_in_language(llm, history, keep, budget, crate::i18n::Lang::default()).await
}

pub(super) async fn compact_in_language(
    llm: &LlmClient,
    history: &mut Vec<Message>,
    keep: usize,
    budget: usize,
    lang: crate::i18n::Lang,
) -> Result<bool, LlmError> {
    let (instruction, heading, acknowledgement) = match lang {
        crate::i18n::Lang::En => (
            "Update the running summary using the next conversation fragment. Keep user constraints, decisions, outstanding tasks and relevant facts. Resolve corrections and avoid repetition. Return only the updated summary in the conversation's language.",
            "[Earlier conversation summary]",
            "I will continue from this context.",
        ),
        crate::i18n::Lang::Zh => (
            "结合下一段对话更新摘要，保留用户约束、决定、未完成的任务和相关事实。合并重复内容并保留最新纠正。用对话所用语言仅输出更新后的摘要。",
            "[早前对话摘要]",
            "了解，我会基于这些背景继续。",
        ),
    };
    let Some(mut split) = history.len().checked_sub(keep).filter(|n| *n > 1) else {
        return Ok(false);
    };
    if let Some(latest) = history.iter().rposition(|message| message.role == "user") {
        split = split.min(latest);
    }
    // Keep each assistant tool call and all its results on the same side.
    while split > 0 && history[split].role == "tool" {
        split -= 1;
    }
    let already_summary = split == 2
        && history[0].content.as_deref().is_some_and(|t| {
            t.starts_with("[Earlier conversation summary]\n") || t.starts_with("[早前对话摘要]\n")
        });
    if split == 0 || already_summary {
        return Ok(false);
    }
    let mut retained = Vec::new();
    let mut image_count: usize = history[split..].iter().map(|m| m.images.len()).sum();
    let mut image_budget =
        budget.saturating_sub(4096 + crate::llm::context_size(&history[split..])) / 2;
    for (index, message) in history[..split].iter().enumerate().rev() {
        let cost = crate::llm::context_size(std::slice::from_ref(message));
        if keep > 1
            && !message.images.is_empty()
            && image_count + message.images.len() <= 2
            && cost <= image_budget
        {
            retained.push(index);
            image_budget -= cost;
            image_count += message.images.len();
        }
    }
    retained.reverse();
    let mut captions = vec![Vec::new(); split];
    let (caption_prompt, omitted) = match lang {
        crate::i18n::Lang::Zh => (
            "简述这张早前的图片，保留可见的文字和与任务有关的细节。",
            "[早前的图片，已省略]",
        ),
        crate::i18n::Lang::En => (
            "Describe this earlier image concisely, including visible text and details relevant to the task.",
            "[Earlier image omitted]",
        ),
    };
    let mut requests = Vec::new();
    for (index, message) in history[..split].iter().enumerate() {
        if retained.contains(&index) {
            continue;
        }
        for image in &message.images {
            requests.push(async move {
                let request = Message::user_with_images(caption_prompt, vec![image.clone()]);
                let caption = if crate::llm::context_size(std::slice::from_ref(&request))
                    .saturating_add(4096)
                    <= budget
                {
                    llm.chat(&[request], None)
                        .await
                        .ok()
                        .and_then(|reply| reply.content)
                } else {
                    None
                };
                (
                    index,
                    caption
                        .filter(|t| !t.trim().is_empty())
                        .unwrap_or_else(|| omitted.into()),
                )
            });
        }
    }
    let descriptions = stream::iter(requests).buffered(3).collect::<Vec<_>>().await;
    for (index, caption) in descriptions {
        captions[index].push(caption);
    }
    let mut transcript = String::new();
    for (index, m) in history[..split].iter().enumerate() {
        if let Some(calls) = &m.tool_calls {
            for call in calls {
                transcript.push_str(&format!(
                    "tool call {}: {} {}\n\n",
                    call.id, call.function.name, call.function.arguments
                ));
            }
        }
        let mut content = m.display_content();
        for caption in &captions[index] {
            content.push('\n');
            content.push_str(caption);
        }
        if content.is_empty() {
            continue;
        }
        transcript.push_str(&m.role);
        transcript.push_str(": ");
        transcript.push_str(&content);
        transcript.push_str("\n\n");
    }
    let Some(summary) = summarize(llm, &transcript, instruction, budget).await? else {
        return Ok(false);
    };

    let mut compacted = vec![
        Message::user(format!("{heading}\n{summary}")),
        Message::assistant(acknowledgement),
    ];
    compacted.extend(retained.into_iter().map(|i| history[i].clone()));
    compacted.extend_from_slice(&history[split..]);
    *history = compacted;
    Ok(true)
}

pub(super) async fn summarize(
    llm: &LlmClient,
    transcript: &str,
    instruction: &str,
    budget: usize,
) -> Result<Option<String>, LlmError> {
    // Summarize every byte before replacing any history. A single long message
    // can span batches; UTF-8 characters are never split.
    let mut remaining = transcript;
    let mut summary = String::new();
    while !remaining.is_empty() {
        let mut batch = summary_prompt(instruction, &summary, remaining, budget);
        if batch.is_none() && !summary.is_empty() {
            // The running summary can itself fill the request. Condense it in
            // bounded chunks before attempting the same unread fragment again.
            let mut prior = summary.as_str();
            let mut shorter = Vec::new();
            while !prior.is_empty() {
                let Some((rest, prompt)) = summary_prompt(
                    "Condense this earlier summary in its own language. Keep only essential decisions, constraints, and pending tasks.",
                    "",
                    prior,
                    budget,
                ) else {
                    return Ok(None);
                };
                let text = llm
                    .chat(&[Message::user(prompt)], None)
                    .await?
                    .content
                    .unwrap_or_default();
                if text.trim().is_empty() {
                    return Ok(None);
                }
                shorter.push(text);
                prior = rest;
            }
            summary = shorter.join("\n");
            batch = summary_prompt(instruction, &summary, remaining, budget);
        }
        let Some((rest, prompt)) = batch else {
            return Ok(None);
        };
        summary = llm
            .chat(&[Message::user(prompt)], None)
            .await?
            .content
            .unwrap_or_default();
        if summary.trim().is_empty() {
            return Ok(None);
        }

        remaining = rest;
    }
    if summary.is_empty() {
        return Ok(None);
    }

    Ok(Some(summary))
}

fn summary_prompt<'a>(
    instruction: &str,
    summary: &str,
    remaining: &'a str,
    budget: usize,
) -> Option<(&'a str, String)> {
    let prefix = format!(
        "{instruction}\n<summary>{}</summary>\n<fragment>",
        super::prompt::escape_xml(summary)
    );
    let mut end = remaining.len().min(MAX_SUMMARY_INPUT_BYTES);
    while end > 0 {
        while !remaining.is_char_boundary(end) {
            end -= 1;
        }
        if end == 0 {
            break;
        }
        let (batch, rest) = remaining.split_at(end);
        let prompt = format!("{prefix}{}</fragment>", super::prompt::escape_xml(batch));
        if crate::llm::context_size(&[Message::user(&prompt)]).saturating_add(4096) <= budget {
            return Some((rest, prompt));
        }
        end /= 2;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn entire_active_tool_turn_survives_compaction() {
        let mock = crate::test_support::MockLlm::start(vec![crate::test_support::reply(
            Message::assistant("older summary"),
        )])
        .await;
        let mut history = vec![
            Message::user("old"),
            Message::assistant("old answer"),
            Message::user("active task"),
        ];
        for id in 0..9 {
            let call: Message = serde_json::from_value(serde_json::json!({"role":"assistant","tool_calls":[{"id":id.to_string(),"type":"function","function":{"name":"read","arguments":"{}"}}]})).unwrap();
            history.push(call);
            history.push(Message::tool(
                id.to_string(),
                format!("original result {id}"),
            ));
        }
        let expected = serde_json::to_value(&history[2..]).unwrap();
        assert!(compact(&mock.client, &mut history).await.unwrap());
        assert_eq!(serde_json::to_value(&history[2..]).unwrap(), expected);
    }

    #[tokio::test]
    async fn compaction_retains_old_images_with_their_original_question() {
        let mock = crate::test_support::MockLlm::start(vec![crate::test_support::reply(
            Message::assistant("summary"),
        )])
        .await;
        let image: Message = serde_json::from_value(serde_json::json!({"role":"user", "content":"what is this?", "images":[{"data_url":"data:image/png;base64,AQID", "width":1, "height":1}]})).unwrap();
        let mut history = vec![
            image,
            Message::assistant("a diagram"),
            Message::user("2"),
            Message::assistant("ok"),
            Message::user("3"),
            Message::assistant("ok"),
        ];
        assert!(compact(&mock.client, &mut history).await.unwrap());
        assert!(
            history
                .iter()
                .any(|m| !m.images.is_empty() && m.content.as_deref() == Some("what is this?"))
        );
    }

    #[tokio::test]
    async fn compaction_keeps_tool_calls_with_their_results() {
        let mock = crate::test_support::MockLlm::start(vec![crate::test_support::reply(
            Message::assistant("summary"),
        )])
        .await;
        let call: Message = serde_json::from_value(serde_json::json!({"role":"assistant","tool_calls":[{"id":"a","type":"function","function":{"name":"read","arguments":"{}"}},{"id":"b","type":"function","function":{"name":"read","arguments":"{}"}}]})).unwrap();
        let mut history = vec![
            Message::user("old"),
            Message::assistant("old reply"),
            Message::user("work"),
            call,
            Message::tool("a", "result a"),
            Message::tool("b", "result b"),
            Message::assistant("done"),
            Message::user("next"),
        ];
        assert!(compact(&mock.client, &mut history).await.unwrap());
        assert!(history[2].tool_calls.is_some());
        assert_eq!(history[3].tool_call_id.as_deref(), Some("a"));
        assert_eq!(history[4].tool_call_id.as_deref(), Some("b"));
    }

    #[tokio::test]
    async fn an_unavailable_image_caption_does_not_abort_compaction() {
        use crate::test_support::{MockLlm, reply};
        let mut mock = MockLlm::start(vec![
            (400, "no vision".into()),
            reply(Message::assistant("summary")),
        ])
        .await;
        let image: Message = serde_json::from_value(serde_json::json!({"role":"user","content":"question","images":[{"data_url":"data:image/png;base64,AQID","width":1,"height":1}]})).unwrap();
        let mut history = vec![image, Message::assistant("answer"), Message::user("latest")];
        assert!(
            compact_in_language(&mock.client, &mut history, 1, 16_000, crate::i18n::Lang::En)
                .await
                .unwrap()
        );
        let _caption_request = mock.request().await;
        assert!(
            mock.request()
                .await
                .to_string()
                .contains("[Earlier image omitted]")
        );
        assert_eq!(history.last().unwrap().content.as_deref(), Some("latest"));
    }

    #[tokio::test]
    async fn an_oversized_running_summary_is_condensed_before_the_next_fragment() {
        use crate::test_support::{MockLlm, reply};
        let mut mock = MockLlm::start(vec![
            reply(Message::assistant("s".repeat(16_000))),
            reply(Message::assistant("short")),
            reply(Message::assistant("short")),
            reply(Message::assistant("done")),
        ])
        .await;
        // One full fragment plus a small tail. The first summary only fits as
        // multiple fragments when submitted on its own.
        let mut transcript = "a".repeat(20_000);
        transcript.push_str("END");
        let budget = 9_000;
        let result = summarize(&mock.client, &transcript, "summarize", budget)
            .await
            .unwrap();
        // Requests may have smaller initial chunks due to the token budget.
        assert!(result.is_some());
        let _first = mock.request().await;
        assert!(
            mock.request()
                .await
                .to_string()
                .contains("Condense this earlier summary")
        );
    }

    #[tokio::test]
    async fn long_unicode_history_is_compacted_without_panicking() {
        let mock = crate::test_support::MockLlm::start(vec![
            crate::test_support::reply(
                Message::assistant("summary"),
            );
            2
        ])
        .await;
        let mut history = vec![
            Message::user("中".repeat(7000)),
            Message::assistant("ok"),
            Message::user("2"),
            Message::assistant("ok"),
            Message::user("3"),
            Message::assistant("ok"),
        ];
        assert!(compact(&mock.client, &mut history).await.unwrap());
        assert!(history[0].content.as_ref().unwrap().contains("summary"));
    }

    #[tokio::test]
    async fn every_old_message_reaches_summary_and_recent_messages_stay_verbatim() {
        use crate::test_support::{MockLlm, reply};
        let mut mock = MockLlm::start(vec![
            reply(Message::assistant("prefix summary")),
            reply(Message::assistant("CRITICAL_MIDDLE_FACT")),
        ])
        .await;
        let mut history = vec![
            Message::user("中".repeat(7000)),
            Message::assistant("first answer"),
            Message::user("CRITICAL_MIDDLE_FACT"),
            Message::assistant("ack"),
            Message::user("recent1"),
            Message::assistant("ok"),
            Message::user("recent2"),
            Message::assistant("ok"),
        ];
        assert!(compact(&mock.client, &mut history).await.unwrap());
        let first = mock.request().await;
        let second = mock.request().await;
        assert!(!first.to_string().contains("CRITICAL_MIDDLE_FACT"));
        assert!(second.to_string().contains("CRITICAL_MIDDLE_FACT"));
        assert!(second.to_string().contains("prefix summary"));
        let sent_history = [&first, &second]
            .into_iter()
            .map(|request| {
                request["messages"][0]["content"]
                    .as_str()
                    .unwrap()
                    .split_once("<fragment>")
                    .unwrap()
                    .1
                    .strip_suffix("</fragment>")
                    .unwrap()
            })
            .collect::<String>();
        assert_eq!(
            sent_history,
            format!(
                "user: {}\n\nassistant: first answer\n\nuser: CRITICAL_MIDDLE_FACT\n\nassistant: ack\n\n",
                "中".repeat(7000)
            )
        );
        assert!(
            history[0]
                .content
                .as_ref()
                .unwrap()
                .contains("CRITICAL_MIDDLE_FACT")
        );
        assert_eq!(history[2].content.as_deref(), Some("recent1"));
        assert_eq!(history[4].content.as_deref(), Some("recent2"));
    }

    #[tokio::test]
    async fn later_batch_error_or_empty_summary_keeps_all_history() {
        use crate::test_support::{MockLlm, reply};
        for response in [(500, "failure".into()), reply(Message::assistant(""))] {
            let mock =
                MockLlm::start(vec![reply(Message::assistant("prefix summary")), response]).await;
            let mut history = vec![
                Message::user("x".repeat(21000)),
                Message::assistant("old"),
                Message::user("1"),
                Message::assistant("2"),
                Message::user("3"),
                Message::assistant("4"),
            ];
            let original = serde_json::to_value(&history).unwrap();
            assert!(!compact(&mock.client, &mut history).await.unwrap_or(false));
            assert_eq!(serde_json::to_value(&history).unwrap(), original);
        }
    }
}
