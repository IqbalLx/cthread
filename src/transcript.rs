//! Reading Claude Code transcripts (`<session>.jsonl`) to find what a thread
//! added since it forked from main, or since its last pull.
//!
//! A fork keeps the message UUIDs of everything it inherited (verified with
//! Claude Code 2.1.332), so the first message in the thread whose UUID main
//! doesn't have is where the new part starts. Claude Code internal detail.

use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// A user or assistant message on the conversation's current branch.
#[derive(Debug, Clone, PartialEq)]
pub struct Msg {
    pub uuid: String,
    pub user: bool,
    /// A prompt the user typed (not a tool result, command or injected text).
    pub prompt: bool,
    pub text: String,
}

/// Every UUID in a transcript, of any entry type.
pub fn uuids(path: &Path) -> HashSet<String> {
    let Ok(s) = std::fs::read_to_string(path) else { return HashSet::new() };
    s.lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter_map(|v| v["uuid"].as_str().map(str::to_string))
        .collect()
}

/// The messages on the current branch, oldest first: the chain of parents
/// from the last message back. Messages rewound away with /rewind stay in
/// the file but are not on this chain. None if the file can't be read.
pub fn read_chain(path: &Path) -> Option<Vec<Msg>> {
    let s = std::fs::read_to_string(path).ok()?;
    let entries: Vec<Value> = s.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
    Some(chain(&entries))
}

fn chain(entries: &[Value]) -> Vec<Msg> {
    let by_uuid: HashMap<&str, &Value> = entries.iter().filter_map(|v| Some((v["uuid"].as_str()?, v))).collect();
    let is_msg = |v: &Value| {
        matches!(v["type"].as_str(), Some("user" | "assistant")) && v["isSidechain"].as_bool() != Some(true)
    };
    let Some(last) = entries.iter().rev().find(|v| is_msg(v) && v["uuid"].is_string()) else { return vec![] };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut cur = Some(last);
    while let Some(v) = cur {
        let id = v["uuid"].as_str().unwrap_or_default();
        if !seen.insert(id.to_string()) {
            break;
        }
        if is_msg(v) {
            out.push(to_msg(v));
        }
        // A compaction boundary has no parent but keeps a logical one.
        let parent = v["parentUuid"].as_str().or(v["logicalParentUuid"].as_str());
        cur = parent.and_then(|p| by_uuid.get(p).copied());
    }
    // Transcripts without parent links (old versions): use file order.
    let linked = entries.iter().any(|v| v["parentUuid"].is_string());
    if !linked {
        return entries.iter().filter(|v| is_msg(v) && v["uuid"].is_string()).map(to_msg).collect();
    }
    out.reverse();
    out
}

fn to_msg(v: &Value) -> Msg {
    let user = v["type"] == "user";
    let content = &v["message"]["content"];
    let mut text = String::new();
    let mut tool_result = false;
    match content {
        Value::String(s) => text.push_str(s),
        Value::Array(blocks) => {
            for b in blocks {
                match b["type"].as_str() {
                    Some("text") => {
                        if !text.is_empty() {
                            text.push('\n');
                        }
                        text.push_str(b["text"].as_str().unwrap_or_default());
                    }
                    Some("tool_result") => tool_result = true,
                    _ => {}
                }
            }
        }
        _ => {}
    }
    let injected = v["isMeta"].as_bool() == Some(true)
        || v["isCompactSummary"].as_bool() == Some(true)
        || ["<command-", "<local-command-", "<bash-", "<system-reminder"].iter().any(|p| text.trim_start().starts_with(p));
    let prompt = user && !tool_result && !injected && !text.trim().is_empty();
    Msg { uuid: v["uuid"].as_str().unwrap_or_default().to_string(), user, prompt, text }
}

/// Where the part main lacks begins, as the summary prompt describes it.
#[derive(Debug, Clone, PartialEq)]
pub enum Start {
    /// The first new message: (is a user prompt, its opening words).
    Message { user: bool, snippet: String },
    /// No readable transcript: the last N prompts, from cthread's own count.
    LastPrompts(u32),
}

impl Start {
    /// A noun phrase for the prompt's `{start}`.
    pub fn describe(&self) -> String {
        match self {
            Start::Message { user: true, snippet } => format!("the user message that begins \"{snippet}\""),
            Start::Message { user: false, snippet } => format!("your reply that begins \"{snippet}\""),
            Start::LastPrompts(1) => "the last user message".into(),
            Start::LastPrompts(n) => format!("the last {n} user messages"),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Delta {
    /// None: nothing new.
    pub start: Option<Start>,
    /// UUID of the thread's last message: the next pull starts after it.
    pub through: Option<String>,
    /// The final reply of the thread's latest turn, within the new part.
    pub last_answer: Option<String>,
}

/// What `thread` (its current branch) has that main and earlier pulls don't.
/// `main` holds main's UUIDs; `pulled_through` is the last message an earlier
/// pull covered. Without shared UUIDs (main's transcript is gone, or the
/// thread was compacted) the last `fallback_prompts` prompts count as new.
pub fn delta(thread: &[Msg], main: &HashSet<String>, pulled_through: Option<&str>, fallback_prompts: u32) -> Delta {
    let shared_end = thread.iter().rposition(|m| main.contains(&m.uuid)).map(|i| i + 1);
    let pulled_end = pulled_through.and_then(|p| thread.iter().position(|m| m.uuid == p)).map(|i| i + 1);
    let start = match shared_end.max(pulled_end) {
        Some(i) => i,
        None => {
            let prompts: Vec<usize> = thread.iter().enumerate().filter(|(_, m)| m.prompt).map(|(i, _)| i).collect();
            match fallback_prompts as usize {
                0 => thread.len(),
                n if n >= prompts.len() => prompts.first().copied().unwrap_or(thread.len()),
                n => prompts[prompts.len() - n],
            }
        }
    };
    let new = &thread[start.min(thread.len())..];
    let answer = |m: &&Msg| !m.user && !m.text.trim().is_empty();
    let first = new.iter().find(|m| m.prompt || answer(m));
    let last_prompt = new.iter().rposition(|m| m.prompt).map(|i| i + 1).unwrap_or(0);
    // The final reply of the latest turn; the replies before it in the
    // same turn are usually progress notes between tool calls.
    let reply = new[last_prompt..].iter().rfind(answer).map(|m| m.text.trim().to_string());
    Delta {
        start: first.map(|m| Start::Message { user: m.user, snippet: snippet(&m.text) }),
        through: thread.last().map(|m| m.uuid.clone()),
        last_answer: reply,
    }
}

/// The opening words of a message, on one line, for quoting in a prompt.
pub fn snippet(text: &str) -> String {
    const MAX: usize = 150;
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ").replace('"', "'");
    if flat.chars().count() <= MAX {
        return flat;
    }
    let cut: String = flat.chars().take(MAX).collect();
    // Cut at a word boundary when there is one.
    let cut = cut.rsplit_once(' ').map(|(a, _)| a.to_string()).filter(|a| a.len() > MAX / 2).unwrap_or(cut);
    format!("{cut}…")
}

/// Fill the summary prompt. A prompt without `{start}` gets a lead-in, so
/// the summary still focuses on the new part.
pub fn fill_prompt(template: &str, start: &Start) -> String {
    let d = start.describe();
    if template.contains("{start}") {
        template.replace("{start}", &d)
    } else {
        format!("The reader already knows everything in this conversation before {d}; focus on what came after. {template}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn user(id: &str, parent: Option<&str>, text: &str) -> Value {
        json!({"type": "user", "uuid": id, "parentUuid": parent, "message": {"role": "user", "content": text}})
    }
    fn asst(id: &str, parent: &str, text: &str) -> Value {
        json!({"type": "assistant", "uuid": id, "parentUuid": parent,
               "message": {"role": "assistant", "content": [{"type": "text", "text": text}, {"type": "tool_use", "id": "t"}]}})
    }
    fn tool_result(id: &str, parent: &str) -> Value {
        json!({"type": "user", "uuid": id, "parentUuid": parent,
               "message": {"role": "user", "content": [{"type": "tool_result", "content": "ok"}]}})
    }
    fn set(ids: &[&str]) -> HashSet<String> {
        ids.iter().map(|s| s.to_string()).collect()
    }

    /// Main: u1 a1. The thread forked after a1, then u2 a2 t2 a3.
    fn thread() -> Vec<Msg> {
        chain(&[
            user("u1", None, "main topic"),
            json!({"type": "attachment", "uuid": "x1", "parentUuid": "u1"}),
            asst("a1", "x1", "main answer"),
            user("u2", Some("a1"), "is paddle   merchant\nof record?"),
            asst("a2", "u2", "Let me check."),
            tool_result("t2", "a2"),
            asst("a3", "t2", "Yes, it is."),
        ])
    }

    #[test]
    fn reads_the_branch_and_classifies() {
        let c = thread();
        let ids: Vec<&str> = c.iter().map(|m| m.uuid.as_str()).collect();
        assert_eq!(ids, ["u1", "a1", "u2", "a2", "t2", "a3"]);
        assert!(c[0].prompt && !c[4].prompt && !c[1].prompt);
        // A rewound branch stays in the file but is skipped.
        let c = chain(&[user("u1", None, "a"), user("old", Some("u1"), "gone"), user("new", Some("u1"), "kept")]);
        let ids: Vec<&str> = c.iter().map(|m| m.uuid.as_str()).collect();
        assert_eq!(ids, ["u1", "new"]);
        // Injected and command messages are not prompts.
        let c = chain(&[
            json!({"type": "user", "uuid": "m", "isMeta": true, "message": {"content": "Caveat"}}),
            json!({"type": "user", "uuid": "c", "message": {"content": "<command-name>/model</command-name>"}}),
        ]);
        assert!(c.iter().all(|m| !m.prompt));
    }

    #[test]
    fn new_part_starts_after_what_main_has() {
        let d = delta(&thread(), &set(&["u1", "x1", "a1", "later-in-main"]), None, 0);
        assert_eq!(d.start, Some(Start::Message { user: true, snippet: "is paddle merchant of record?".into() }));
        assert_eq!(d.through.as_deref(), Some("a3"));
        assert_eq!(d.last_answer.as_deref(), Some("Yes, it is."));
    }

    #[test]
    fn earlier_pulls_are_skipped() {
        let main = set(&["u1", "a1"]);
        let d = delta(&thread(), &main, Some("a3"), 0);
        assert_eq!(d.start, None);
        assert_eq!(d.last_answer, None);
        // Pulled up to a2: the rest of that turn is new, starting at a reply.
        let d = delta(&thread(), &main, Some("a2"), 0);
        assert_eq!(d.start, Some(Start::Message { user: false, snippet: "Yes, it is.".into() }));
        assert_eq!(d.last_answer.as_deref(), Some("Yes, it is."));
        // An unknown pull point is ignored.
        assert!(delta(&thread(), &main, Some("gone"), 0).start.is_some());
    }

    #[test]
    fn fallback_counts_prompts() {
        let d = delta(&thread(), &HashSet::new(), None, 1);
        assert_eq!(d.start, Some(Start::Message { user: true, snippet: "is paddle merchant of record?".into() }));
        let d = delta(&thread(), &HashSet::new(), None, 5);
        assert!(matches!(d.start, Some(Start::Message { ref snippet, .. }) if snippet == "main topic"));
        assert_eq!(delta(&thread(), &HashSet::new(), None, 0).start, None);
    }

    #[test]
    fn prompts_and_snippets() {
        let long = "word ".repeat(60);
        let s = snippet(&long);
        assert!(s.ends_with('…') && s.chars().count() <= 151, "{s}");
        assert_eq!(snippet("say \"hi\""), "say 'hi'");
        let st = Start::Message { user: true, snippet: "hi".into() };
        assert_eq!(fill_prompt("Before {start}.", &st), "Before the user message that begins \"hi\".");
        assert!(fill_prompt("Sum it.", &Start::LastPrompts(2)).starts_with(
            "The reader already knows everything in this conversation before the last 2 user messages; focus"
        ));
    }
}
