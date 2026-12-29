//! Presentation and prefix comparison of reconstructed wire bodies.
use serde_json::Value;

pub fn conversation(body: &Value) -> &[Value] {
    let items = body["messages"].as_array().or_else(|| body["input"].as_array()).map(Vec::as_slice).unwrap_or_default();
    if items.first().is_some_and(|m| m["role"] == "system") { &items[1..] } else { items }
}

fn prompt(body: &Value) -> &Value {
    if let Some(value) = body.get("system").or_else(|| body.get("instructions")) {
        return value;
    }
    if body["messages"][0]["role"] == "system" { &body["messages"][0]["content"] } else { &Value::Null }
}

pub fn sections(body: &Value) -> Vec<(String, String)> {
    let p = prompt(body);
    let text = if let Some(blocks) = p.as_array() {
        blocks.iter().filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n")
    } else {
        p.as_str().unwrap_or_default().to_string()
    };
    let mut sections = vec![("System prompt".to_string(), String::new())];
    for line in text.split_inclusive('\n') {
        if line.starts_with('#')
            && let Some(title) = line.trim_start_matches('#').strip_prefix(' ')
        {
            sections.push((title.trim().to_owned(), String::new()));
        }
        sections.last_mut().unwrap().1.push_str(line);
    }
    sections
}

/// The first observable prefix change, not a claim about provider cache eviction.
pub fn diff(a: &Value, b: &Value) -> String {
    if prompt(a) != prompt(b) {
        let (x, y) = (sections(a), sections(b));
        for i in 0..x.len().max(y.len()) {
            if x.get(i) != y.get(i) {
                let title = &y.get(i).or_else(|| x.get(i)).unwrap().0;
                return format!("System prompt changed at section {title}");
            }
        }
        return "System prompt block metadata changed".into();
    }
    if a["tools"] != b["tools"] {
        return "Tools changed".into();
    }
    let (x, y) = (conversation(a), conversation(b));
    for i in 0..x.len().max(y.len()) {
        if x.get(i) != y.get(i) {
            return format!("Message {} changed", i + 1);
        }
    }
    if a != b { "Request settings changed" } else { "Identical requests" }.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn first_change() {
        let a = json!({"instructions":"Base\n## Skills\none","input":[1,2],"tools":[]});
        let mut b = a.clone();
        assert_eq!(diff(&a, &b), "Identical requests");
        b["input"][1] = json!(3);
        assert_eq!(diff(&a, &b), "Message 2 changed");
        b["tools"] = json!([1]);
        assert_eq!(diff(&a, &b), "Tools changed");
        b["instructions"] = json!("Base\n## Skills\ntwo");
        assert_eq!(diff(&a, &b), "System prompt changed at section Skills");
    }
}
