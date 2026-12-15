//! OpenAI Chat Completions <-> Devin payload/event mapping.
use crate::devin::{Event, Finish, Model, Msg, Payload, Tc, ToolDef, Usage};
use serde_json::{Value, json};

const MAX_TOOL_DESC: usize = 6_998;

fn parts(content: &Value) -> Result<(String, Vec<(String, String)>), String> {
    let Some(arr) = content.as_array() else {
        return Ok((content.as_str().unwrap_or_default().to_string(), vec![]));
    };
    let (mut text, mut images) = (vec![], vec![]);
    for p in arr {
        match p["type"].as_str() {
            Some("text") => text.push(p["text"].as_str().unwrap_or_default()),
            Some("image_url") => {
                let url = p["image_url"]["url"]
                    .as_str()
                    .or(p["image_url"].as_str())
                    .unwrap_or_default();
                let (mime, data) = url
                    .strip_prefix("data:")
                    .and_then(|r| r.split_once(";base64,"))
                    .ok_or("image_url must be a base64 data: URL")?;
                images.push((mime.to_string(), data.to_string()));
            }
            t => return Err(format!("unsupported content part type {t:?}")),
        }
    }
    Ok((text.join("\n"), images))
}

pub fn to_payload(req: &Value, models: &[Model]) -> Result<Payload, String> {
    let name = req["model"].as_str().ok_or("`model` is required")?;
    let effort = req["reasoning_effort"]
        .as_str()
        .or(req["reasoning"]["effort"].as_str());
    // A family id picks a variant by reasoning effort; an exact variant uid is used as-is.
    let (model, uid) = models
        .iter()
        .find(|m| m.id == name)
        .map(|m| (m, m.resolve(effort)))
        .or_else(|| {
            models
                .iter()
                .find(|m| m.uids.iter().any(|u| u == name))
                .map(|m| (m, name.to_string()))
        })
        .ok_or_else(|| {
            format!(
                "model {name:?} is unknown or not available on your Devin plan; see GET /v1/models"
            )
        })?;

    let mut system = vec![];
    let mut messages = vec![];
    for m in req["messages"]
        .as_array()
        .ok_or("`messages` must be an array")?
    {
        let (text, images) = parts(&m["content"])?;
        match m["role"].as_str() {
            Some("system" | "developer") => system.push(text),
            Some("user") => messages.push(Msg {
                source: 1,
                text,
                images,
                ..Default::default()
            }),
            Some("assistant") => messages.push(Msg {
                source: 2,
                text,
                images,
                tool_calls: m["tool_calls"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .map(|t| Tc {
                                id: t["id"].as_str().unwrap_or_default().into(),
                                name: t["function"]["name"].as_str().unwrap_or_default().into(),
                                arguments: t["function"]["arguments"]
                                    .as_str()
                                    .unwrap_or("{}")
                                    .into(),
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
                reasoning: m["reasoning_content"]
                    .as_str()
                    .or(m["reasoning"].as_str())
                    .map(Into::into),
                signature: m["reasoning_signature"].as_str().map(Into::into),
                ..Default::default()
            }),
            Some("tool") => messages.push(Msg {
                source: 4,
                text,
                images,
                tool_call_id: Some(
                    m["tool_call_id"]
                        .as_str()
                        .ok_or("tool message needs tool_call_id")?
                        .into(),
                ),
                ..Default::default()
            }),
            r => return Err(format!("unsupported message role {r:?}")),
        }
    }
    if messages.is_empty() {
        return Err("no user messages".into());
    }

    let tools = req["tools"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter(|t| t["type"] == "function")
                .map(|t| {
                    let f = &t["function"];
                    let d = f["description"].as_str().unwrap_or_default();
                    ToolDef {
                        name: f["name"].as_str().unwrap_or_default().into(),
                        description: if d.chars().count() > MAX_TOOL_DESC {
                            format!(
                                "{}...",
                                d.chars().take(MAX_TOOL_DESC - 3).collect::<String>()
                            )
                        } else {
                            d.into()
                        },
                        parameters: f.get("parameters").unwrap_or(&json!({})).to_string(),
                    }
                })
                .collect()
        })
        .unwrap_or_default();

    let asked = req["max_completion_tokens"]
        .as_u64()
        .or(req["max_tokens"].as_u64());
    Ok(Payload {
        system: (!system.is_empty()).then(|| system.join("\n\n")),
        messages,
        tools,
        model_uid: uid,
        max_output: asked.map_or(model.max_output, |n| n.clamp(1, model.max_output)),
    })
}

/// Turns Devin events into OpenAI `chat.completion.chunk` values.
pub struct Renderer {
    id: String,
    created: u64,
    model: String,
    with_usage: bool,
    started: bool,
    tools: Vec<(String, String)>,
    finish: Option<Finish>,
    usage: Usage,
}

impl Renderer {
    pub fn new(model: &str, with_usage: bool) -> Self {
        Renderer {
            id: format!("chatcmpl-{}", uuid::Uuid::new_v4().simple()),
            created: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
            model: model.into(),
            with_usage,
            started: false,
            tools: vec![],
            finish: None,
            usage: Usage::default(),
        }
    }

    fn chunk(&self, delta: Value, finish: Option<&str>) -> Value {
        json!({"id": self.id, "object": "chat.completion.chunk", "created": self.created, "model": self.model,
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})
    }

    pub fn push(&mut self, ev: Event) -> Result<Vec<Value>, String> {
        let mut out = vec![];
        if !self.started {
            self.started = true;
            out.push(self.chunk(json!({"role": "assistant", "content": ""}), None));
        }
        let delta = match ev {
            Event::Text(t) => json!({"content": t}),
            Event::Reasoning(t) => json!({"reasoning_content": t}),
            Event::Signature(s) => json!({"reasoning_signature": s}),
            Event::ToolStart { id, name } => {
                if self.tools.iter().any(|(i, _)| *i == id) {
                    return Ok(out);
                }
                self.tools.push((id.clone(), String::new()));
                let index = self.tools.len() - 1;
                json!({"tool_calls": [{"index": index, "id": id, "type": "function", "function": {"name": name, "arguments": ""}}]})
            }
            Event::ToolArgs { id, delta } => {
                let index = match id {
                    Some(id) => self.tools.iter().position(|(i, _)| *i == id),
                    None => self.tools.len().checked_sub(1),
                }
                .ok_or("Devin sent arguments for an unknown tool call")?;
                self.tools[index].1.push_str(&delta);
                json!({"tool_calls": [{"index": index, "function": {"arguments": delta}}]})
            }
            Event::Finish(f) => {
                self.finish = Some(f);
                return Ok(out);
            }
            Event::Usage(u) => {
                // Snapshots: a frame may carry only some counters, so keep earlier ones.
                self.usage.input = u.input.or(self.usage.input);
                self.usage.output = u.output.or(self.usage.output);
                self.usage.cache_read = u.cache_read.or(self.usage.cache_read);
                self.usage.cache_write = u.cache_write.or(self.usage.cache_write);
                return Ok(out);
            }
        };
        out.push(self.chunk(delta, None));
        Ok(out)
    }

    pub fn finish(mut self) -> Result<Vec<Value>, String> {
        let mut out = if self.started {
            vec![]
        } else {
            self.push(Event::Text(String::new()))?
        };
        // Never hand the client a truncated tool call to execute.
        for (_, args) in &self.tools {
            let ok = serde_json::from_str::<Value>(if args.is_empty() { "{}" } else { args })
                .is_ok_and(|v| v.is_object());
            if !ok {
                return Err("Devin sent invalid tool arguments".into());
            }
        }
        let reason = match self.finish {
            Some(Finish::Length) => "length",
            _ if !self.tools.is_empty() => "tool_calls",
            _ => "stop",
        };
        out.push(self.chunk(json!({}), Some(reason)));
        let u = &self.usage;
        if self.with_usage
            && (u.input.is_some()
                || u.output.is_some()
                || u.cache_read.is_some()
                || u.cache_write.is_some())
        {
            let prompt =
                u.input.unwrap_or(0) + u.cache_read.unwrap_or(0) + u.cache_write.unwrap_or(0);
            let completion = u.output.unwrap_or(0);
            out.push(json!({"id": self.id, "object": "chat.completion.chunk", "created": self.created, "model": self.model,
                "choices": [], "usage": {
                    "prompt_tokens": prompt, "completion_tokens": completion, "total_tokens": prompt + completion,
                    "prompt_tokens_details": {"cached_tokens": u.cache_read.unwrap_or(0), "cache_write_tokens": u.cache_write.unwrap_or(0)},
                }}));
        }
        Ok(out)
    }
}

/// Collapse chunks into a non-streaming `chat.completion`.
pub fn merge(chunks: &[Value]) -> Value {
    let (mut content, mut reasoning, mut signature) = (String::new(), String::new(), String::new());
    let mut tools: Vec<Value> = vec![];
    let (mut reason, mut usage) = (Value::Null, Value::Null);
    for c in chunks {
        if !c["usage"].is_null() {
            usage = c["usage"].clone();
        }
        let ch = &c["choices"][0];
        if !ch["finish_reason"].is_null() {
            reason = ch["finish_reason"].clone();
        }
        let d = &ch["delta"];
        content += d["content"].as_str().unwrap_or_default();
        reasoning += d["reasoning_content"].as_str().unwrap_or_default();
        signature += d["reasoning_signature"].as_str().unwrap_or_default();
        for t in d["tool_calls"].as_array().into_iter().flatten() {
            let i = t["index"].as_u64().unwrap_or(0) as usize;
            if tools.len() <= i {
                tools.push(json!({"id": t["id"], "type": "function", "function": {"name": t["function"]["name"], "arguments": ""}}));
            }
            let a = tools[i]["function"]["arguments"]
                .as_str()
                .unwrap_or_default()
                .to_string()
                + t["function"]["arguments"].as_str().unwrap_or_default();
            tools[i]["function"]["arguments"] = a.into();
        }
    }
    let first = &chunks[0];
    let mut msg = json!({"role": "assistant", "content": content});
    if !reasoning.is_empty() {
        msg["reasoning_content"] = reasoning.into();
    }
    if !signature.is_empty() {
        msg["reasoning_signature"] = signature.into();
    }
    if !tools.is_empty() {
        msg["tool_calls"] = tools.into();
    }
    let mut out = json!({"id": first["id"], "object": "chat.completion", "created": first["created"], "model": first["model"],
        "choices": [{"index": 0, "message": msg, "finish_reason": reason}]});
    if !usage.is_null() {
        out["usage"] = usage;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devin::parse_catalog;

    fn models() -> Vec<Model> {
        parse_catalog(
            &json!({"families": [{"family_uid": "swe-2", "slug": "swe-2", "family_label": "SWE-2", "variants": [
            {"model_uid": "swe-2-medium", "label": "Medium"}, {"model_uid": "swe-2-high", "label": "High"}]}]}),
        )
    }

    #[test]
    fn maps_request() {
        let req = json!({"model": "swe-2", "reasoning_effort": "medium", "max_tokens": 10, "messages": [
            {"role": "system", "content": "be nice"},
            {"role": "user", "content": [{"type": "text", "text": "hi"}, {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}}]},
            {"role": "assistant", "content": "", "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "f", "arguments": "{}"}}]},
            {"role": "tool", "tool_call_id": "c1", "content": "ok"}],
            "tools": [{"type": "function", "function": {"name": "f", "description": "d", "parameters": {"type": "object"}}}]});
        let p = to_payload(&req, &models()).unwrap();
        assert_eq!(p.model_uid, "swe-2-medium");
        assert_eq!(p.system.as_deref(), Some("be nice"));
        assert_eq!(p.max_output, 10);
        assert_eq!(
            p.messages[0].images,
            vec![("image/png".to_string(), "AAAA".to_string())]
        );
        assert_eq!(p.messages[2].source, 4);
        assert_eq!(p.tools[0].parameters, r#"{"type":"object"}"#);
        assert!(to_payload(&json!({"model": "nope", "messages": []}), &models()).is_err());
        let exact = to_payload(
            &json!({"model": "swe-2-high", "messages": [{"role": "user", "content": "x"}]}),
            &models(),
        )
        .unwrap();
        assert_eq!(exact.model_uid, "swe-2-high");
    }

    #[test]
    fn renders_and_merges_tool_call() {
        let mut r = Renderer::new("m", true);
        let mut chunks = vec![];
        for ev in [
            Event::Reasoning("think".into()),
            Event::ToolStart {
                id: "c1".into(),
                name: "f".into(),
            },
            Event::ToolArgs {
                id: Some("c1".into()),
                delta: "{\"a\":".into(),
            },
            Event::ToolArgs {
                id: None,
                delta: "1}".into(),
            },
            Event::Usage(Usage {
                input: Some(3),
                output: Some(2),
                ..Default::default()
            }),
            Event::Finish(Finish::Stop),
        ] {
            chunks.extend(r.push(ev).unwrap());
        }
        chunks.extend(r.finish().unwrap());
        let m = merge(&chunks);
        assert_eq!(m["choices"][0]["finish_reason"], "tool_calls");
        assert_eq!(m["choices"][0]["message"]["reasoning_content"], "think");
        assert_eq!(
            m["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"],
            "{\"a\":1}"
        );
        assert_eq!(m["usage"]["total_tokens"], 5);
    }

    #[test]
    fn truncated_tool_args_fail() {
        let mut r = Renderer::new("m", false);
        r.push(Event::ToolStart {
            id: "c".into(),
            name: "f".into(),
        })
        .unwrap();
        r.push(Event::ToolArgs {
            id: None,
            delta: "{\"a".into(),
        })
        .unwrap();
        assert!(r.finish().is_err());
    }
}
