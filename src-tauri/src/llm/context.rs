use crate::llm::provider::Message;
use crate::llm::tokenizer::Tokenizer;
use anyhow::Result;

pub struct ContextManager;

impl ContextManager {
    pub fn prune_messages(messages: Vec<Message>, max_tokens: usize) -> Result<Vec<Message>> {
        let mut pruned = Vec::new();
        let mut budget = max_tokens;

        // 1. Always keep system prompt if present (usually first)
        let mut msgs_to_process = messages.clone();
        if let Some(first) = msgs_to_process.first() {
            if first.role == "system" {
                let system_msg = msgs_to_process.remove(0);
                let count = Tokenizer::count_message_tokens(&system_msg)?;
                if count < budget {
                    pruned.push(system_msg);
                    budget = budget.saturating_sub(count);
                }
            }
        }

        // 2. Process remaining in reverse (newest first)
        let mut history = Vec::new();
        for msg in msgs_to_process.into_iter().rev() {
            let count = Tokenizer::count_message_tokens(&msg)?;

            if count <= budget {
                history.push(msg);
                budget -= count;
            } else {
                // Budget exceeded
                break;
            }
        }

        // 3. Reassemble
        history.reverse();
        pruned.extend(history);

        Ok(pruned)
    }

    /// Merge every `role: "system"` message into a single system message at the
    /// head of the list, joined by blank lines, preserving their relative order.
    ///
    /// Nebula normally sends several system messages (active system prompt,
    /// skills block, compaction summary). Chat templates on some
    /// OpenAI-compatible servers — vLLM's in particular — assume exactly one
    /// leading system turn and either error or drop the extras. Enabled
    /// per-provider via `ProviderConfig::squash_system_messages`.
    ///
    /// Non-system messages keep their order. Empty system messages are dropped;
    /// if there are no system messages at all the list is returned untouched.
    pub fn squash_system_messages(messages: Vec<Message>) -> Vec<Message> {
        if !messages.iter().any(|m| m.role == "system") {
            return messages;
        }

        let mut system_parts: Vec<String> = Vec::new();
        let mut rest: Vec<Message> = Vec::with_capacity(messages.len());
        // Keep the first system message as the carrier so its id/created_at
        // survive; only its content is replaced with the merged text.
        let mut carrier: Option<Message> = None;

        for msg in messages {
            if msg.role == "system" {
                let text = msg.content.clone().unwrap_or_default();
                if !text.trim().is_empty() {
                    system_parts.push(text);
                }
                if carrier.is_none() {
                    carrier = Some(msg);
                }
            } else {
                rest.push(msg);
            }
        }

        if system_parts.is_empty() {
            // Every system message was blank — drop them rather than sending an
            // empty leading turn, which some servers also reject.
            return rest;
        }

        let mut out = Vec::with_capacity(rest.len() + 1);
        let mut head = carrier.expect("carrier set whenever a system message exists");
        head.content = Some(system_parts.join("\n\n"));
        out.push(head);
        out.extend(rest);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::tokenizer::Tokenizer;

    fn msg(role: &str, content: &str) -> Message {
        Message {
            id: None,
            role: role.to_string(),
            content: Some(content.to_string()),
            reasoning_content: None,
            tool_calls: None,
            tool_call_id: None,
            attachments: None,
            created_at: None,
        }
    }

    #[test]
    fn prune_empty_input_returns_empty() {
        let out = ContextManager::prune_messages(vec![], 1000).unwrap();
        assert!(out.is_empty());
    }

    #[test]
    fn prune_with_huge_budget_keeps_everything() {
        let msgs = vec![
            msg("system", "you are a helpful assistant"),
            msg("user", "hello"),
            msg("assistant", "hi"),
            msg("user", "how are you?"),
        ];
        let out = ContextManager::prune_messages(msgs.clone(), 1_000_000).unwrap();
        assert_eq!(out.len(), msgs.len());
        assert_eq!(out[0].role, "system");
        assert_eq!(out.last().unwrap().content.as_deref(), Some("how are you?"));
    }

    #[test]
    fn prune_preserves_system_message_at_head() {
        let msgs = vec![
            msg("system", "system prompt"),
            msg("user", "u1"),
            msg("assistant", "a1"),
            msg("user", "u2"),
        ];
        let sys_tokens = Tokenizer::count_message_tokens(&msgs[0]).unwrap();
        let last_tokens = Tokenizer::count_message_tokens(&msgs[3]).unwrap();
        // Budget for system + last only.
        let out = ContextManager::prune_messages(msgs, sys_tokens + last_tokens + 1).unwrap();
        assert_eq!(out.first().unwrap().role, "system");
        assert_eq!(out.last().unwrap().content.as_deref(), Some("u2"));
    }

    #[test]
    fn prune_evicts_oldest_first_when_over_budget() {
        let msgs = vec![
            msg("user", "first message"),
            msg("assistant", "second message"),
            msg("user", "third message"),
            msg("assistant", "fourth message"),
        ];
        // Budget for last 2 messages only.
        let last_two_tokens: usize = msgs[2..]
            .iter()
            .map(|m| Tokenizer::count_message_tokens(m).unwrap())
            .sum();
        let out = ContextManager::prune_messages(msgs, last_two_tokens).unwrap();
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].content.as_deref(), Some("third message"));
        assert_eq!(out[1].content.as_deref(), Some("fourth message"));
    }

    #[test]
    fn prune_with_zero_budget_drops_everything() {
        let msgs = vec![msg("system", "sys"), msg("user", "u")];
        let out = ContextManager::prune_messages(msgs, 0).unwrap();
        assert!(out.is_empty(), "with zero budget nothing should fit");
    }

    #[test]
    fn prune_no_system_message_still_works() {
        let msgs = vec![
            msg("user", "u1"),
            msg("assistant", "a1"),
            msg("user", "u2"),
        ];
        let out = ContextManager::prune_messages(msgs, 1_000_000).unwrap();
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].role, "user");
    }

    #[test]
    fn prune_preserves_chronological_order_in_output() {
        let msgs = vec![
            msg("system", "sys"),
            msg("user", "1"),
            msg("assistant", "2"),
            msg("user", "3"),
            msg("assistant", "4"),
        ];
        let out = ContextManager::prune_messages(msgs, 1_000_000).unwrap();
        let order: Vec<&str> = out.iter().filter_map(|m| m.content.as_deref()).collect();
        assert_eq!(order, vec!["sys", "1", "2", "3", "4"]);
    }

    #[test]
    fn squash_merges_all_system_messages_into_a_single_head() {
        let msgs = vec![
            msg("system", "prompt"),
            msg("system", "skills"),
            msg("user", "hi"),
            msg("system", "summary"),
            msg("assistant", "yo"),
        ];
        let out = ContextManager::squash_system_messages(msgs);

        assert_eq!(out.len(), 3);
        assert_eq!(out[0].role, "system");
        assert_eq!(out[0].content.as_deref(), Some("prompt\n\nskills\n\nsummary"));
        let roles: Vec<&str> = out.iter().map(|m| m.role.as_str()).collect();
        assert_eq!(roles, vec!["system", "user", "assistant"]);
    }

    #[test]
    fn squash_is_a_noop_without_system_messages() {
        let msgs = vec![msg("user", "hi"), msg("assistant", "yo")];
        let out = ContextManager::squash_system_messages(msgs.clone());
        let roles: Vec<&str> = out.iter().map(|m| m.role.as_str()).collect();
        assert_eq!(roles, vec!["user", "assistant"]);
        assert_eq!(out.len(), msgs.len());
    }

    #[test]
    fn squash_drops_blank_system_messages_entirely() {
        let msgs = vec![msg("system", "   "), msg("user", "hi")];
        let out = ContextManager::squash_system_messages(msgs);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].role, "user");
    }

    #[test]
    fn squash_preserves_tool_call_linkage_on_non_system_messages() {
        let mut tool_result = msg("tool", "result");
        tool_result.tool_call_id = Some("call_1".to_string());
        let msgs = vec![msg("user", "hi"), msg("system", "sys"), tool_result];
        let out = ContextManager::squash_system_messages(msgs);

        assert_eq!(out[0].role, "system");
        assert_eq!(out[2].tool_call_id.as_deref(), Some("call_1"));
    }
}
