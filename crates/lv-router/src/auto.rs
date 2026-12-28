//! Choosing a model by what is asked: by how much a prompt resembles example phrases
//! (semantic), or by rules that judge how hard it is (complexity). Only the decisions are here; the
//! gateway reads the prompt, embeds it and redirects the request.

use serde_json::Value;

/// How hard a prompt looks, from easiest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tier {
    Simple,
    Medium,
    Complex,
    Reasoning,
}

impl Tier {
    pub fn as_str(self) -> &'static str {
        match self {
            Tier::Simple => "simple",
            Tier::Medium => "medium",
            Tier::Complex => "complex",
            Tier::Reasoning => "reasoning",
        }
    }
}

/// Asked for careful, multi-step thought.
const REASONING: &[&str] = &[
    "step by step",
    "step-by-step",
    "prove",
    "proof",
    "derive",
    "reason through",
    "think carefully",
    "think through",
    "work out",
    "chain of thought",
    "rigorous",
];

/// Words of hard, technical subjects.
const TECHNICAL: &[&str] = &[
    "algorithm",
    "architecture",
    "distributed",
    "concurrency",
    "concurrent",
    "optimiz",
    "optimis",
    "complexity",
    "database",
    "schema",
    "kubernetes",
    "theorem",
    "equation",
    "integral",
    "regression",
    "compiler",
    "protocol",
    "cryptograph",
    "latency",
    "trade-off",
    "tradeoff",
    "analy",
    "debug",
    "refactor",
];

/// Signs of code.
const CODE: &[&str] =
    &["```", "fn ", "def ", "class ", "function ", "=>", "#include", "select ", "import ", "};", "</", "::"];

/// How hard `text` looks: a score (each rule that holds adds 1) and its tier, with the rules that
/// held. Asking for careful reasoning is the reasoning tier whatever the score.
pub fn complexity(text: &str) -> (u32, Tier, Vec<&'static str>) {
    let lower = text.to_lowercase();
    let words = lower.split_whitespace().count();
    let mut held = Vec::new();
    if words > 60 {
        held.push("long");
    }
    if words > 300 {
        held.push("very long");
    }
    if CODE.iter().any(|c| lower.contains(c)) {
        held.push("code");
    }
    if TECHNICAL.iter().filter(|t| lower.contains(*t)).count() >= 2 {
        held.push("technical");
    }
    let questions = lower.matches('?').count();
    let listed = lower
        .lines()
        .filter(|l| {
            let l = l.trim_start();
            l.starts_with("- ")
                || l.starts_with("* ")
                || l.split_once(['.', ')'])
                    .is_some_and(|(n, _)| !n.is_empty() && n.len() <= 2 && n.chars().all(|c| c.is_ascii_digit()))
        })
        .count();
    if questions >= 3 || listed >= 3 {
        held.push("several parts");
    }
    let score = held.len() as u32;
    let reasoning = REASONING.iter().any(|r| lower.contains(r));
    if reasoning {
        held.push("asks for reasoning");
    }
    let tier = match (reasoning, score) {
        (true, _) => Tier::Reasoning,
        (false, 0) => Tier::Simple,
        (false, 1) => Tier::Medium,
        (false, _) => Tier::Complex,
    };
    (score, tier, held)
}

/// Cosine similarity; 0 for empty or mismatched vectors.
pub fn cosine(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let (mut dot, mut na, mut nb) = (0f32, 0f32, 0f32);
    for (x, y) in a.iter().zip(b) {
        dot += x * y;
        na += x * x;
        nb += y * y;
    }
    if na == 0.0 || nb == 0.0 { 0.0 } else { dot / (na.sqrt() * nb.sqrt()) }
}

/// The route whose closest example is closest to `prompt`, if that is at least `threshold`, with
/// its similarity. Routes are `(model, example vectors)`; the first wins a tie.
pub fn closest<'a>(prompt: &[f32], routes: &'a [(String, Vec<Vec<f32>>)], threshold: f32) -> Option<(&'a str, f32)> {
    let mut best: Option<(&str, f32)> = None;
    for (model, examples) in routes {
        let s = examples.iter().map(|e| cosine(prompt, e)).fold(f32::MIN, f32::max);
        if best.is_none_or(|(_, b)| s > b) {
            best = Some((model, s));
        }
    }
    best.filter(|(_, s)| *s >= threshold)
}

/// The text a request asks about: the last user message of a chat (OpenAI's or Anthropic's), or a
/// Responses `input`, or a completion's `prompt`. Text parts are joined; anything else is skipped.
pub fn prompt_text(body: &Value) -> Option<String> {
    fn text_of(content: &Value) -> Option<String> {
        match content {
            Value::String(s) => Some(s.clone()),
            Value::Array(parts) => {
                let texts: Vec<&str> = parts
                    .iter()
                    .filter_map(|p| match p {
                        Value::String(s) => Some(s.as_str()),
                        _ => p.get("text").and_then(Value::as_str),
                    })
                    .collect();
                (!texts.is_empty()).then(|| texts.join("\n"))
            }
            _ => None,
        }
    }
    if let Some(messages) = body.get("messages").and_then(Value::as_array) {
        return messages.iter().rev().find(|m| m["role"] == "user").and_then(|m| text_of(&m["content"]));
    }
    if let Some(input) = body.get("input") {
        if let Some(items) = input.as_array().filter(|a| a.iter().any(|i| i.get("role").is_some())) {
            return items.iter().rev().find(|m| m["role"] == "user").and_then(|m| text_of(&m["content"]));
        }
        return text_of(input);
    }
    body.get("prompt").and_then(text_of)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn complexity_tiers() {
        assert_eq!(complexity("What is the capital of France?").1, Tier::Simple);
        assert_eq!(complexity("Fix this: ```let x = 1```").1, Tier::Medium);
        let (_, tier, held) = complexity(
            "Design a distributed database schema and explain the concurrency algorithm:\n```sql\nselect 1\n```",
        );
        assert_eq!((tier, held), (Tier::Complex, vec!["code", "technical"]));
        assert_eq!(complexity("Prove that there are infinitely many primes.").1, Tier::Reasoning);
        let parts = "1. What is A?\n2. What is B?\n3. What is C?";
        assert_eq!(complexity(parts).2, vec!["several parts"]);
        assert_eq!(complexity(&"word ".repeat(400)).2, vec!["long", "very long"]);
    }

    #[test]
    fn closest_route_above_threshold() {
        let routes = vec![
            ("coder".to_string(), vec![vec![1.0, 0.0], vec![0.9, 0.1]]),
            ("chat".to_string(), vec![vec![0.0, 1.0]]),
        ];
        assert_eq!(closest(&[1.0, 0.05], &routes, 0.8).map(|r| r.0), Some("coder"));
        assert_eq!(closest(&[0.1, 1.0], &routes, 0.8).map(|r| r.0), Some("chat"));
        assert_eq!(closest(&[1.0, 1.0], &routes, 0.9), None);
        assert_eq!(cosine(&[1.0], &[1.0, 2.0]), 0.0);
        assert_eq!(cosine(&[0.0, 0.0], &[1.0, 2.0]), 0.0);
    }

    #[test]
    fn prompt_text_of_each_api() {
        let chat = json!({"messages": [{"role": "system", "content": "s"}, {"role": "user", "content": "first"},
                                        {"role": "assistant", "content": "a"},
                                        {"role": "user", "content": [{"type": "text", "text": "last"}, {"type": "image_url"}]}]});
        assert_eq!(prompt_text(&chat).as_deref(), Some("last"));
        assert_eq!(prompt_text(&json!({"input": "hello"})).as_deref(), Some("hello"));
        let items = json!({"input": [{"role": "user", "content": [{"type": "input_text", "text": "q"}]}]});
        assert_eq!(prompt_text(&items).as_deref(), Some("q"));
        assert_eq!(prompt_text(&json!({"prompt": ["a", "b"]})).as_deref(), Some("a\nb"));
        assert_eq!(prompt_text(&json!({"model": "x"})), None);
    }
}
