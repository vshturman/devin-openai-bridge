//! Devin Local protocol: CLI discovery, credentials, catalog, chat request/stream.
//! Ported from https://github.com/mizorewww/pi-devin (auth + catalog come from the local Devin CLI).
use crate::wire::*;
use futures_util::StreamExt;
use rand::Rng;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;
use tokio::sync::mpsc;

const FALLBACK_VERSION: &str = "3000.11.92";
const DEFAULT_SERVER: &str = "https://server.codeium.com";
const IDLE_TIMEOUT: Duration = Duration::from_secs(300);
const LEVELS: [&str; 7] = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];
const DEFAULT_ORDER: [&str; 7] = ["high", "medium", "max", "xhigh", "low", "minimal", "off"];

// ---------- CLI + credentials ----------

pub struct Creds {
    pub api_key: String,
    pub server: String,
}

fn home() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_default()
}

pub fn find_cli() -> Option<PathBuf> {
    let h = home();
    let mut c: Vec<PathBuf> = std::env::var_os("DEVIN_CLI")
        .map(PathBuf::from)
        .into_iter()
        .collect();
    c.extend([
        h.join(".local/bin/devin"),
        h.join(".devin/bin/devin"),
        "/opt/homebrew/bin/devin".into(),
        "/usr/local/bin/devin".into(),
        "/Applications/Devin.app/Contents/Resources/app/extensions/windsurf/devin/bin/devin".into(),
    ]);
    if let Some(path) = std::env::var_os("PATH") {
        let exe = if cfg!(windows) { "devin.exe" } else { "devin" };
        c.extend(std::env::split_paths(&path).map(|p| p.join(exe)));
    }
    c.into_iter().find(|p| p.is_file())
}

async fn run_cli(args: &[&str]) -> Result<String, String> {
    let bin = find_cli()
        .ok_or("Devin CLI not found. Install it or set DEVIN_CLI to the `devin` binary.")?;
    let out = tokio::time::timeout(
        Duration::from_secs(30),
        tokio::process::Command::new(bin)
            .args(args)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| "devin CLI timed out".to_string())?
    .map_err(|e| format!("cannot run devin CLI: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "devin {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn parse_toml_strings(text: &str) -> BTreeMap<String, String> {
    text.lines()
        .filter_map(|l| {
            let (k, v) = l.split_once('=')?;
            let v = v.trim().strip_prefix('"')?.strip_suffix('"')?;
            Some((k.trim().to_string(), v.to_string()))
        })
        .collect()
}

/// Read each call so a refreshed `devin auth login` is picked up without restart.
pub fn read_creds() -> Result<Creds, String> {
    let path = home().join(".local/share/devin/credentials.toml");
    let text = std::fs::read_to_string(&path).map_err(|_| {
        format!(
            "no Devin credentials at {}. Run `devin auth login`.",
            path.display()
        )
    })?;
    let m = parse_toml_strings(&text);
    let api_key = m
        .get("windsurf_api_key")
        .or_else(|| m.get("api_key"))
        .filter(|k| !k.is_empty())
        .ok_or("credentials.toml has no api key. Run `devin auth login`.")?
        .clone();
    let server = m
        .get("api_server_url")
        .cloned()
        .unwrap_or_else(|| DEFAULT_SERVER.into());
    Ok(Creds {
        api_key,
        server: server.trim_end_matches('/').to_string(),
    })
}

pub async fn client_version() -> String {
    static V: tokio::sync::OnceCell<String> = tokio::sync::OnceCell::const_new();
    V.get_or_init(|| async {
        let raw = std::env::var("DEVIN_CLIENT_VERSION")
            .ok()
            .or(run_cli(&["version"]).await.ok());
        raw.as_deref()
            .and_then(find_version)
            .unwrap_or(FALLBACK_VERSION.into())
    })
    .await
    .clone()
}

fn find_version(s: &str) -> Option<String> {
    s.split(|c: char| !(c.is_ascii_digit() || c == '.'))
        .find(|t| t.split('.').count() == 3 && t.split('.').all(|p| !p.is_empty()))
        .map(String::from)
}

// ---------- catalog ----------

#[derive(Clone, Debug)]
pub struct Model {
    pub id: String,
    pub name: String,
    pub context: u64,
    pub max_output: u64,
    pub levels: BTreeMap<String, String>,
    pub uids: Vec<String>,
}

impl Model {
    pub fn reasoning(&self) -> bool {
        self.levels.keys().any(|l| l != "off")
    }

    /// Variant uid for a reasoning effort; unknown/absent effort falls back to the family default.
    pub fn resolve(&self, effort: Option<&str>) -> String {
        let want = effort.map(|e| if e == "none" { "off" } else { e });
        want.and_then(|e| self.levels.get(e))
            .or_else(|| DEFAULT_ORDER.iter().find_map(|l| self.levels.get(*l)))
            .or(self.uids.first())
            .cloned()
            .unwrap_or_else(|| self.id.clone())
    }
}

fn level_of(uid: &str, label: &str) -> &'static str {
    let from = |s: &str| {
        let s = s.to_lowercase().replace('_', "-");
        let last = s.rsplit(['-', ' ']).next().unwrap_or("").to_string();
        match last.as_str() {
            "none" => Some("off"),
            "x-high" => Some("xhigh"),
            _ => LEVELS.iter().find(|l| **l == last).copied(),
        }
        .or_else(|| s.contains("thinking").then_some("high"))
    };
    from(label).or_else(|| from(uid)).unwrap_or(
        if label.to_lowercase().contains("thinking")
            && !label.to_lowercase().contains("no thinking")
        {
            "high"
        } else {
            "off"
        },
    )
}

/// Fast lanes are separate paid tiers, not effort levels.
fn is_paid_lane(uid: &str) -> bool {
    let u = uid.to_lowercase();
    ["priority", "fast", "lightning", "thinking-1m"]
        .iter()
        .any(|k| u.contains(k))
}

pub fn parse_catalog(v: &Value) -> Vec<Model> {
    let empty = vec![];
    v["families"]
        .as_array()
        .unwrap_or(&empty)
        .iter()
        .filter_map(|f| {
            let variants = f["variants"].as_array()?;
            let all: Vec<&Value> = variants
                .iter()
                .filter(|x| x["model_uid"].as_str().is_some())
                .collect();
            let plain: Vec<&Value> = all
                .iter()
                .copied()
                .filter(|x| !is_paid_lane(x["model_uid"].as_str().unwrap()))
                .collect();
            let src = if plain.is_empty() { all } else { plain };
            let mut levels = BTreeMap::new();
            for x in &src {
                let uid = x["model_uid"].as_str().unwrap();
                levels
                    .entry(level_of(uid, x["label"].as_str().unwrap_or("")).to_string())
                    .or_insert_with(|| uid.to_string());
            }
            let first = src.first()?;
            let m = Model {
                id: ["slug", "family_uid"]
                    .iter()
                    .find_map(|k| f[k].as_str().filter(|s| !s.is_empty()))?
                    .to_string(),
                name: f["family_label"].as_str().unwrap_or_default().to_string(),
                context: first["max_context_tokens"].as_u64().unwrap_or(256_000),
                max_output: first["max_output_tokens"].as_u64().unwrap_or(128_000),
                uids: src
                    .iter()
                    .map(|x| x["model_uid"].as_str().unwrap().to_string())
                    .collect(),
                levels,
            };
            Some(m)
        })
        .collect()
}

pub async fn load_catalog() -> Result<Vec<Model>, String> {
    let out = run_cli(&["models", "list", "--format", "json"]).await?;
    let v: Value =
        serde_json::from_str(&out).map_err(|e| format!("bad `devin models list` output: {e}"))?;
    let models = parse_catalog(&v);
    if models.is_empty() {
        return Err("Devin CLI returned an empty model catalog".into());
    }
    Ok(models)
}

/// Variant uids this account may use, from GetCliModelConfigs: entries carrying an upsell
/// (field 33, e.g. "Upgrade to Pro") are locked. `None` if the lookup fails.
pub async fn load_available(http: &reqwest::Client) -> Option<std::collections::HashSet<String>> {
    let creds = read_creds().ok()?;
    let version = client_version().await;
    let mut body = vec![];
    put_bytes(&mut body, 1, &metadata(&creds.api_key, &version));
    let bytes = http
        .post(format!(
            "{}/exa.api_server_pb.ApiServerService/GetCliModelConfigs",
            creds.server
        ))
        .header("Authorization", format!("Basic {0}-{0}", creds.api_key))
        .header("Content-Type", "application/proto")
        .header("Connect-Protocol-Version", "1")
        .header("Sentry-Trace", sentry_trace())
        .timeout(Duration::from_secs(15))
        .body(body)
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?
        .bytes()
        .await
        .ok()?;
    parse_available(&bytes)
}

fn parse_available(bytes: &[u8]) -> Option<std::collections::HashSet<String>> {
    let mut ok = std::collections::HashSet::new();
    for (n, v) in fields(bytes).ok()? {
        let Some(e) = (n == 1).then(|| v.bytes()).flatten() else {
            continue;
        };
        let e = fields(e).ok()?;
        if e.iter().any(|(k, _)| *k == 33) {
            continue;
        }
        if let Some(uid) = e
            .iter()
            .find_map(|(k, v)| (*k == 22).then(|| v.str()).flatten())
        {
            ok.insert(uid.to_string());
        }
    }
    (!ok.is_empty()).then_some(ok)
}

/// Drop variants the account cannot use, and families left with none.
pub fn filter_available(models: Vec<Model>, ok: &std::collections::HashSet<String>) -> Vec<Model> {
    models
        .into_iter()
        .filter_map(|mut m| {
            m.uids.retain(|u| ok.contains(u));
            m.levels.retain(|_, u| ok.contains(u));
            (!m.uids.is_empty()).then_some(m)
        })
        .collect()
}

// ---------- chat request ----------

pub struct Tc {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Default)]
pub struct Msg {
    /// protobuf source: 1 user, 2 assistant, 4 tool
    pub source: u64,
    pub text: String,
    pub images: Vec<(String, String)>,
    pub tool_calls: Vec<Tc>,
    pub tool_call_id: Option<String>,
    pub reasoning: Option<String>,
    pub signature: Option<String>,
}

pub struct ToolDef {
    pub name: String,
    pub description: String,
    pub parameters: String,
}

pub struct Payload {
    pub system: Option<String>,
    pub messages: Vec<Msg>,
    pub tools: Vec<ToolDef>,
    pub model_uid: String,
    pub max_output: u64,
}

#[derive(Clone)]
pub struct Ids {
    pub cascade: String,
    pub trajectory: String,
    pub slug: String,
}

impl Ids {
    pub fn new() -> Self {
        const A: [&str; 16] = [
            "amber", "bold", "brave", "calm", "eager", "gentle", "golden", "jolly", "keen",
            "lucky", "mellow", "quiet", "swift", "vivid", "warm", "wise",
        ];
        const N: [&str; 16] = [
            "ash", "badger", "brook", "cedar", "comet", "coral", "falcon", "fern", "grove",
            "heron", "lark", "otter", "pine", "reef", "river", "wren",
        ];
        let mut r = rand::rng();
        Ids {
            cascade: uuid::Uuid::new_v4().to_string(),
            trajectory: uuid::Uuid::new_v4().to_string(),
            slug: format!("{}-{}", A[r.random_range(0..16)], N[r.random_range(0..16)]),
        }
    }
}

/// Mirrors what the Devin CLI (chisel-agent) sends: ide_name "devin-cli", chisel extension.
fn metadata(api_key: &str, version: &str) -> Vec<u8> {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "windows",
        _ => "linux",
    };
    let mut rnd = [0u8; 366];
    rand::rng().fill(&mut rnd[..]);
    let hex: String = rnd.iter().map(|b| format!("{b:02x}")).collect();
    let mut m = vec![];
    put_str(&mut m, 1, "devin-cli");
    put_str(&mut m, 2, version);
    put_str(&mut m, 3, api_key);
    put_str(&mut m, 4, "en");
    put_str(&mut m, 5, os);
    put_str(&mut m, 7, version);
    put_str(&mut m, 12, "chisel");
    put_str(&mut m, 28, "chisel");
    put_str(&mut m, 31, &hex);
    m
}

fn encode_msg(m: &Msg, last: bool) -> Vec<u8> {
    let mut o = vec![];
    put_str(&mut o, 1, &uuid::Uuid::new_v4().to_string());
    put_varint(&mut o, 2, m.source);
    put_str(&mut o, 3, &m.text);
    for tc in &m.tool_calls {
        let mut t = vec![];
        put_str(&mut t, 1, &tc.id);
        put_str(&mut t, 2, &tc.name);
        put_str(&mut t, 3, &tc.arguments);
        put_bytes(&mut o, 6, &t);
    }
    if let Some(id) = &m.tool_call_id {
        put_str(&mut o, 7, id);
    }
    if last {
        let mut c = vec![];
        put_varint(&mut c, 1, 1); // EPHEMERAL cache breakpoint on the newest input
        put_bytes(&mut o, 8, &c);
    }
    for (mime, data) in &m.images {
        let mut i = vec![];
        put_str(&mut i, 1, data);
        put_str(&mut i, 2, mime);
        put_bytes(&mut o, 10, &i);
    }
    if let Some(r) = &m.reasoning {
        put_str(&mut o, 11, r);
        if let Some(s) = &m.signature {
            put_str(&mut o, 12, s);
            put_str(
                &mut o,
                18,
                if s.starts_with("sealed.") {
                    "sealed"
                } else {
                    "non-sealed"
                },
            );
        }
    }
    o
}

pub fn build_request(
    p: &Payload,
    ids: &Ids,
    api_key: &str,
    version: &str,
    user_id: Option<&str>,
) -> Vec<u8> {
    let mut o = vec![];
    put_bytes(&mut o, 1, &metadata(api_key, version));
    if let Some(s) = &p.system {
        put_str(&mut o, 2, s);
    }
    for (i, m) in p.messages.iter().enumerate() {
        put_bytes(&mut o, 3, &encode_msg(m, i + 1 == p.messages.len()));
    }
    put_varint(&mut o, 7, 5);
    let mut cfg = vec![];
    put_varint(&mut cfg, 1, 1);
    put_varint(&mut cfg, 2, p.max_output);
    put_varint(&mut cfg, 3, 400);
    put_f64(&mut cfg, 5, 1.0);
    put_varint(&mut cfg, 7, 40);
    put_f64(&mut cfg, 8, 0.95);
    put_bytes(&mut o, 8, &cfg);
    for t in &p.tools {
        let mut b = vec![];
        put_str(&mut b, 1, &t.name);
        put_str(&mut b, 2, &t.description);
        put_str(&mut b, 3, &t.parameters);
        put_bytes(&mut o, 10, &b);
    }
    let mut tr = vec![];
    put_str(&mut tr, 1, &ids.trajectory);
    put_varint(&mut tr, 3, 4);
    put_varint(&mut tr, 4, 14);
    put_bytes(&mut o, 15, &tr);
    put_str(&mut o, 16, &ids.cascade);
    put_varint(&mut o, 20, 1);
    put_str(&mut o, 21, &p.model_uid);
    put_str(&mut o, 22, &uuid::Uuid::new_v4().to_string());
    // Current CLIs send "<user id>:<petname>"; older ones sent the bare petname.
    match user_id {
        Some(u) => put_str(&mut o, 28, &format!("{u}:{}", ids.slug)),
        None => put_str(&mut o, 28, &ids.slug),
    }
    o
}

fn sentry_trace() -> String {
    format!(
        "{}-{}-0",
        uuid::Uuid::new_v4().simple(),
        &uuid::Uuid::new_v4().simple().to_string()[..16]
    )
}

/// The account's `user-<hash>` id from GetUserStatus (response field 1.36), cached per api key.
/// Best effort: on any failure chat falls back to the bare session slug.
async fn user_id(http: &reqwest::Client, creds: &Creds, version: &str) -> Option<String> {
    static CACHE: std::sync::Mutex<Option<(String, String)>> = std::sync::Mutex::new(None);
    if let Some((k, id)) = &*CACHE.lock().unwrap()
        && *k == creds.api_key
    {
        return Some(id.clone());
    }
    let mut body = vec![];
    put_bytes(&mut body, 1, &metadata(&creds.api_key, version));
    let resp = http
        .post(format!(
            "{}/exa.seat_management_pb.SeatManagementService/GetUserStatus",
            creds.server
        ))
        .header("Authorization", format!("Basic {0}-{0}", creds.api_key))
        .header("Content-Type", "application/proto")
        .header("Connect-Protocol-Version", "1")
        .header("Sentry-Trace", sentry_trace())
        .timeout(Duration::from_secs(15))
        .body(body)
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?;
    let bytes = resp.bytes().await.ok()?;
    let status = fields(&bytes)
        .ok()?
        .into_iter()
        .find_map(|(n, v)| (n == 1).then(|| v.bytes()).flatten())?;
    let id = fields(status)
        .ok()?
        .into_iter()
        .find_map(|(n, v)| (n == 36).then(|| v.str()).flatten())?;
    if !id.starts_with("user-") {
        return None;
    }
    *CACHE.lock().unwrap() = Some((creds.api_key.clone(), id.clone()));
    Some(id)
}

// ---------- response ----------

#[derive(Debug, PartialEq, Clone, Copy)]
pub enum Finish {
    Stop,
    ToolCalls,
    Length,
}

#[derive(Debug, Default, Clone)]
pub struct Usage {
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub cache_read: Option<u64>,
    pub cache_write: Option<u64>,
}

#[derive(Debug)]
pub enum Event {
    Text(String),
    Reasoning(String),
    Signature(String),
    ToolStart { id: String, name: String },
    ToolArgs { id: Option<String>, delta: String },
    Finish(Finish),
    Usage(Usage),
}

pub fn decode_frame(proto: &[u8]) -> Result<Vec<Event>, String> {
    let mut ev = vec![];
    let mut signature = None;
    for (num, v) in fields(proto)? {
        match (num, v) {
            (3, Val::Bytes(_)) => ev.extend(v.str().filter(|s| !s.is_empty()).map(Event::Text)),
            (9, Val::Bytes(_)) => {
                ev.extend(v.str().filter(|s| !s.is_empty()).map(Event::Reasoning))
            }
            (10, Val::Bytes(_)) => signature = v.str().filter(|s| !s.is_empty()),
            (6, Val::Bytes(b)) => {
                let (mut id, mut name, mut args) = (None, None, None);
                for (n, iv) in fields(b)? {
                    match n {
                        1 => id = iv.str(),
                        2 => name = iv.str(),
                        3 => args = iv.str(),
                        _ => {}
                    }
                }
                if let (Some(id), Some(name)) = (&id, name) {
                    ev.push(Event::ToolStart {
                        id: id.clone(),
                        name,
                    });
                }
                if let Some(delta) = args {
                    ev.push(Event::ToolArgs { id, delta });
                }
            }
            (5, Val::Varint(n)) => match n {
                11 | 7 | 13 => return Err(format!("Devin stopped generation (finish code {n})")),
                10 => ev.push(Event::Finish(Finish::ToolCalls)),
                1 | 3 | 5 | 9 => ev.push(Event::Finish(Finish::Length)),
                _ => ev.push(Event::Finish(Finish::Stop)),
            },
            (7, Val::Bytes(b)) => {
                let mut u = Usage::default();
                for (n, sv) in fields(b)? {
                    if let Val::Varint(x) = sv {
                        match n {
                            2 => u.input = Some(x),
                            3 => u.output = Some(x),
                            4 => u.cache_write = Some(x),
                            5 => u.cache_read = Some(x),
                            _ => {}
                        }
                    }
                }
                ev.push(Event::Usage(u));
            }
            (28, Val::Bytes(b)) => ev.extend(decode_metrics(b)?.map(Event::Usage)),
            _ => {}
        }
    }
    ev.extend(signature.map(Event::Signature));
    Ok(ev)
}

fn decode_metrics(buf: &[u8]) -> Result<Option<Usage>, String> {
    let mut u = Usage::default();
    let mut any = false;
    for (n, v) in fields(buf)? {
        let (2, Val::Bytes(m)) = (n, v) else { continue };
        let (mut name, mut value) = (None, None);
        for (n, iv) in fields(m)? {
            match (n, iv) {
                (5, _) => name = iv.str(),
                (4, Val::Bytes(dims)) => {
                    for (dn, dv) in fields(dims)? {
                        if let (2, Val::Bytes(b)) = (dn, dv) {
                            value = b.try_into().ok().map(f32::from_le_bytes);
                        }
                    }
                }
                _ => {}
            }
        }
        let (Some(name), Some(x)) = (name, value) else {
            continue;
        };
        if !x.is_finite() || x < 0.0 {
            continue;
        }
        let x = Some(x.round() as u64);
        let slot = match name.as_str() {
            "input_tokens" => &mut u.input,
            "output_tokens" => &mut u.output,
            s if s.contains("cached") || s.contains("cache_read") => &mut u.cache_read,
            s if s.contains("cache_creation") => &mut u.cache_write,
            _ => continue,
        };
        *slot = x;
        any = true;
    }
    Ok(any.then_some(u))
}

/// Send one GetChatMessage call and push decoded events to `tx`.
/// Returns Ok on clean completion or when the receiver went away.
pub async fn chat(
    http: &reqwest::Client,
    creds: &Creds,
    version: &str,
    p: &Payload,
    ids: &Ids,
    tx: mpsc::Sender<Event>,
) -> Result<(), String> {
    let uid = user_id(http, creds, version).await;
    let proto = build_request(p, ids, &creds.api_key, version, uid.as_deref());
    let compress = proto.len() > 2048;
    let mut req = http
        .post(format!(
            "{}/exa.api_server_pb.ApiServerService/GetChatMessage",
            creds.server
        ))
        .header("Authorization", format!("Basic {0}-{0}", creds.api_key))
        .header("Content-Type", "application/connect+proto")
        .header("Connect-Protocol-Version", "1")
        .header(
            "Sentry-Trace",
            format!(
                "{}-{}-0",
                uuid::Uuid::new_v4().simple(),
                &uuid::Uuid::new_v4().simple().to_string()[..16]
            ),
        )
        .body(frame(&proto, compress));
    if compress {
        req = req.header("Connect-Content-Encoding", "gzip");
    }
    let resp = req
        .send()
        .await
        .map_err(|e| format!("Devin request failed: {e}"))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(format!(
            "GetChatMessage HTTP {status}: {}",
            body.chars().take(300).collect::<String>()
        ));
    }
    let mut body = resp.bytes_stream();
    let mut buf = Vec::new();
    loop {
        let chunk = tokio::time::timeout(IDLE_TIMEOUT, body.next())
            .await
            .map_err(|_| "Devin stream timed out waiting for a response".to_string())?;
        let Some(chunk) = chunk else {
            return Err("Devin stream ended without an EOS trailer".into());
        };
        buf.extend_from_slice(&chunk.map_err(|e| format!("Devin stream error: {e}"))?);
        while let Some(f) = next_frame(&mut buf)? {
            match f {
                Frame::End(Some(e)) => return Err(e),
                Frame::End(None) => return Ok(()),
                Frame::Data(d) => {
                    for e in decode_frame(&d)? {
                        if tx.send(e).await.is_err() {
                            return Ok(());
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog() -> Value {
        serde_json::json!({"families":[{"family_label":"SWE-2","family_uid":"swe-2","slug":"swe-2","variants":[
            {"model_uid":"swe-2-medium","label":"SWE-2 Medium","max_context_tokens":200000,"max_output_tokens":64000},
            {"model_uid":"swe-2-high","label":"SWE-2 High"},
            {"model_uid":"swe-2-max","label":"SWE-2 Max"},
            {"model_uid":"swe-2-high-fast","label":"SWE-2 High Fast"}]}]})
    }

    #[test]
    fn catalog_levels() {
        let m = &parse_catalog(&catalog())[0];
        assert_eq!(m.id, "swe-2");
        assert_eq!(m.context, 200000);
        assert_eq!(m.uids.len(), 3);
        assert_eq!(m.resolve(Some("max")), "swe-2-max");
        assert_eq!(m.resolve(Some("low")), "swe-2-high");
        assert_eq!(m.resolve(None), "swe-2-high");
        assert!(m.reasoning());
    }

    #[test]
    fn version() {
        assert_eq!(
            find_version("devin 3000.10.27\n").as_deref(),
            Some("3000.10.27")
        );
        assert_eq!(find_version("nope"), None);
    }

    #[test]
    fn toml() {
        let m = parse_toml_strings(
            "windsurf_api_key = \"k$1\"\n# x\napi_server_url = \"https://a/\"\n",
        );
        assert_eq!(m["windsurf_api_key"], "k$1");
    }

    #[test]
    fn decode_text_tool_finish() {
        let mut tc = vec![];
        put_str(&mut tc, 1, "c1");
        put_str(&mut tc, 2, "read");
        put_str(&mut tc, 3, "{}");
        let mut f = vec![];
        put_str(&mut f, 3, "hello");
        put_bytes(&mut f, 6, &tc);
        put_varint(&mut f, 5, 10);
        let ev = decode_frame(&f).unwrap();
        assert!(matches!(&ev[0], Event::Text(t) if t == "hello"));
        assert!(matches!(&ev[1], Event::ToolStart { id, name } if id == "c1" && name == "read"));
        assert!(matches!(&ev[2], Event::ToolArgs { delta, .. } if delta == "{}"));
        assert!(matches!(ev[3], Event::Finish(Finish::ToolCalls)));
        let mut bad = vec![];
        put_varint(&mut bad, 5, 11);
        assert!(decode_frame(&bad).is_err());
    }

    #[test]
    fn request_has_model_and_prompt() {
        let p = Payload {
            system: Some("sys".into()),
            messages: vec![Msg {
                source: 1,
                text: "hi".into(),
                ..Default::default()
            }],
            tools: vec![],
            model_uid: "swe-2-high".into(),
            max_output: 100,
        };
        let r = build_request(&p, &Ids::new(), "key", "1.2.3", Some("user-abc"));
        let f = fields(&r).unwrap();
        assert!(
            f.iter()
                .any(|(n, v)| *n == 21 && v.str().as_deref() == Some("swe-2-high"))
        );
        assert!(
            f.iter()
                .any(|(n, v)| *n == 2 && v.str().as_deref() == Some("sys"))
        );
    }
}
