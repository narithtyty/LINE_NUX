use serde_json::Value;

/// Extract human-readable plain text from a LINE Flex Message JSON payload for
/// full-text search indexing (SQLite FTS5) and copy-to-clipboard actions.
///
/// Traverses `bubble`, `carousel` (`contents`), `header`, `hero`, `body`, `footer`,
/// `box` (`contents`), `text` (including `span` children joined on the same line),
/// and `button.action.label`. Falls back to `alt_text.trim()` when JSON is invalid
/// or contains no textual components.
pub fn extract_flex_plain_text(alt_text: &str, flex_json: &str) -> String {
    let trimmed_alt = alt_text.trim();
    let Ok(root) = serde_json::from_str::<Value>(flex_json) else {
        return trimmed_alt.to_string();
    };

    let mut lines: Vec<String> = Vec::new();
    collect_flex_node(&root, &mut lines, 0);

    // Deduplicate consecutive blank lines and trim outer blanks.
    let mut cleaned: Vec<String> = Vec::with_capacity(lines.len());
    for line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if cleaned.last().is_some_and(|prev| !prev.is_empty()) {
                cleaned.push(String::new());
            }
        } else {
            cleaned.push(trimmed.to_string());
        }
    }
    while cleaned.last().is_some_and(|l| l.is_empty()) {
        cleaned.pop();
    }

    if cleaned.is_empty() {
        trimmed_alt.to_string()
    } else {
        cleaned.join("\n")
    }
}

const MAX_FLEX_DEPTH: usize = 32;

fn collect_flex_node(node: &Value, out: &mut Vec<String>, depth: usize) {
    if depth > MAX_FLEX_DEPTH {
        return;
    }
    let Some(obj) = node.as_object() else {
        return;
    };

    let node_type = obj.get("type").and_then(Value::as_str).unwrap_or("");
    match node_type {
        "carousel" => {
            if let Some(items) = obj.get("contents").and_then(Value::as_array) {
                for (idx, item) in items.iter().enumerate() {
                    if idx > 0 && !out.is_empty() {
                        out.push(String::new());
                    }
                    collect_flex_node(item, out, depth + 1);
                }
            }
        }
        "bubble" => {
            for section in ["header", "hero", "body", "footer"] {
                if let Some(sec) = obj.get(section) {
                    collect_flex_node(sec, out, depth + 1);
                }
            }
        }
        "box" => {
            if let Some(children) = obj.get("contents").and_then(Value::as_array) {
                for child in children {
                    collect_flex_node(child, out, depth + 1);
                }
            }
        }
        "text" => {
            if let Some(spans) = obj.get("contents").and_then(Value::as_array) {
                let mut combined = String::new();
                for span in spans {
                    if let Some(t) = span.get("text").and_then(Value::as_str) {
                        combined.push_str(t);
                    }
                }
                if !combined.trim().is_empty() {
                    out.push(combined);
                    return;
                }
            }
            if let Some(t) = obj.get("text").and_then(Value::as_str) {
                if !t.trim().is_empty() {
                    out.push(t.to_string());
                }
            }
        }
        "button" => {
            if let Some(label) = obj
                .get("action")
                .and_then(|a| a.get("label"))
                .and_then(Value::as_str)
            {
                if !label.trim().is_empty() {
                    out.push(label.to_string());
                }
            }
        }
        _ => {
            // Handle wrapper objects (e.g. `{ "type": "flex", "contents": { ... } }`)
            if let Some(contents) = obj.get("contents") {
                if contents.is_object() {
                    collect_flex_node(contents, out, depth + 1);
                } else if let Some(arr) = contents.as_array() {
                    for item in arr {
                        collect_flex_node(item, out, depth + 1);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_plain_text_from_thai_bank_bubble_including_spans_and_buttons() {
        let bubble_json = r#"{
            "type": "bubble",
            "header": {
                "type": "box",
                "layout": "vertical",
                "contents": [
                    { "type": "text", "text": "แจ้งเตือนเงินเข้าบัญชี", "weight": "bold" }
                ]
            },
            "body": {
                "type": "box",
                "layout": "vertical",
                "contents": [
                    { "type": "text", "text": "ยอดเงินโอนเข้า" },
                    {
                        "type": "text",
                        "contents": [
                            { "type": "span", "text": "1,250.00 " },
                            { "type": "span", "text": "บาท" }
                        ]
                    },
                    { "type": "separator" },
                    { "type": "text", "text": "จากบัญชี: นายสมชาย ใจดี" }
                ]
            },
            "footer": {
                "type": "box",
                "layout": "vertical",
                "contents": [
                    {
                        "type": "button",
                        "action": {
                            "type": "uri",
                            "label": "ดูสลิปรายการ",
                            "uri": "https://example.com/slip"
                        }
                    }
                ]
            }
        }"#;

        let extracted = extract_flex_plain_text("แจ้งเตือนเงินเข้า", bubble_json);
        assert_eq!(
            extracted,
            "แจ้งเตือนเงินเข้าบัญชี\nยอดเงินโอนเข้า\n1,250.00 บาท\nจากบัญชี: นายสมชาย ใจดี\nดูสลิปรายการ"
        );
    }

    #[test]
    fn extracts_plain_text_from_carousel_bubbles() {
        let carousel_json = r#"{
            "type": "carousel",
            "contents": [
                {
                    "type": "bubble",
                    "body": {
                        "type": "box",
                        "layout": "vertical",
                        "contents": [
                            { "type": "text", "text": "การ์ดที่ 1" },
                            { "type": "text", "text": "รายละเอียด 1" }
                        ]
                    }
                },
                {
                    "type": "bubble",
                    "body": {
                        "type": "box",
                        "layout": "vertical",
                        "contents": [
                            { "type": "text", "text": "การ์ดที่ 2" }
                        ]
                    },
                    "footer": {
                        "type": "box",
                        "layout": "vertical",
                        "contents": [
                            {
                                "type": "button",
                                "action": { "type": "message", "label": "เลือกการ์ดนี้", "text": "เลือก 2" }
                            }
                        ]
                    }
                }
            ]
        }"#;

        let extracted = extract_flex_plain_text("เมนูสินค้า", carousel_json);
        assert!(extracted.contains("การ์ดที่ 1"));
        assert!(extracted.contains("รายละเอียด 1"));
        assert!(extracted.contains("การ์ดที่ 2"));
        assert!(extracted.contains("เลือกการ์ดนี้"));
        assert!(extracted.contains("\n\n"));
    }

    #[test]
    fn falls_back_to_alt_text_on_invalid_or_empty_json() {
        assert_eq!(
            extract_flex_plain_text("  ใบเสร็จรับเงิน  ", "{not valid json"),
            "ใบเสร็จรับเงิน"
        );
        assert_eq!(
            extract_flex_plain_text("รูปภาพ Flex", r#"{"type":"bubble"}"#),
            "รูปภาพ Flex"
        );
    }
}
