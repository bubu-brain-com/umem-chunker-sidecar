//! HTTP write adapter for per-message chunking and passthrough.
use std::env;

use tiny_http::{Header, Response, Server};

fn env_or_die(key: &str) -> String {
    match env::var(key) {
        Ok(v) if !v.trim().is_empty() => v,
        _ => {
            eprintln!("[chunker-sidecar] FATAL: {} not set — required env (without a tenant, writes would silently land in a default tenant)", key);
            std::process::exit(1);
        }
    }
}

/// A named tier from the env format "name:chars".
#[derive(Clone)]
struct Tier {
    name: String,
    chars: usize,
}

struct Config {
    kernel_url: String,
    kernel_token: Option<String>,
    tenant: String,
    listen: String,
    /// resolved tier table (never empty — falls back to a default tier)
    tiers: Vec<Tier>,
    default_tier: String,
    chunk_chars: usize, // legacy field for /health backward compat ("chunkChars")
    min_chunk: usize,   // env-configurable (SIDECAR_MIN_CHUNK, default 40)
}

fn valid_tier_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 24
        && n.chars()
            .next()
            .map(|c| c.is_ascii_lowercase())
            .unwrap_or(false)
        && n.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

fn parse_tiers(raw: &str) -> Result<Vec<Tier>, String> {
    let mut out = Vec::new();
    for part in raw.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let (name, chars) = match part.split_once(':') {
            Some((n, c)) => (n.trim(), c.trim()),
            None => return Err(format!("tier format 'name:chars' violated: '{}'", part)),
        };
        // "off" is reserved (bypass identifier)
        if name == "off" {
            return Err("tier name 'off' is reserved (bypass mode) — choose another name".into());
        }
        if !valid_tier_name(name) {
            return Err(format!(
                "invalid tier name (a-z0-9_- , 1–24 chars, lowercase): '{}'",
                name
            ));
        }
        if out.iter().any(|t: &Tier| t.name == name) {
            return Err(format!("duplicate tier name: '{}'", name));
        }
        let c: usize = chars
            .parse()
            .map_err(|_| format!("tier '{}' chars is not a number: '{}'", name, chars))?;
        if !(80..=4000).contains(&c) {
            return Err(format!("tier '{}' chars {} outside 80–4000", name, c));
        }
        out.push(Tier {
            name: name.to_string(),
            chars: c,
        });
    }
    Ok(out)
}

fn load_config() -> Config {
    let kernel_url =
        env::var("SIDECAR_KERNEL_URL").unwrap_or_else(|_| "http://127.0.0.1:18791".into());
    let kernel_token = env::var("SIDECAR_KERNEL_TOKEN")
        .ok()
        .filter(|s| !s.is_empty());
    let tenant = env_or_die("SIDECAR_TENANT");
    let listen = env::var("SIDECAR_LISTEN").unwrap_or_else(|_| "127.0.0.1:28793".into());
    let legacy_chars: usize = env::var("SIDECAR_CHUNK_CHARS")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|&c: &usize| (80..=4000).contains(&c))
        .unwrap_or(300);

    // tiers from env; fallback is ONE default tier (v0.1 compatibility)
    let tiers = match env::var("SIDECAR_CHUNK_TIERS") {
        Ok(raw) if !raw.trim().is_empty() => match parse_tiers(&raw) {
            Ok(t) if !t.is_empty() => t,
            Ok(_) => vec![Tier {
                name: "default".into(),
                chars: legacy_chars,
            }],
            Err(e) => {
                eprintln!(
                    "[chunker-sidecar] FATAL: SIDECAR_CHUNK_TIERS invalid: {}",
                    e
                );
                std::process::exit(1);
            }
        },
        _ => vec![Tier {
            name: "default".into(),
            chars: legacy_chars,
        }],
    };
    // default tier; unknown -> abort at startup
    let default_tier = match env::var("SIDECAR_CHUNK_DEFAULT_TIER") {
        Ok(d) if !d.trim().is_empty() => {
            if !tiers.iter().any(|t| t.name == d.trim()) {
                eprintln!("[chunker-sidecar] FATAL: SIDECAR_CHUNK_DEFAULT_TIER '{}' unknown (available: {})", d.trim(),
                    tiers.iter().map(|t| t.name.clone()).collect::<Vec<_>>().join(", "));
                std::process::exit(1);
            }
            d.trim().to_string()
        }
        _ => tiers[0].name.clone(),
    };
    let min_chunk: usize = env::var("SIDECAR_MIN_CHUNK")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|&m: &usize| (1..=1000).contains(&m))
        .unwrap_or(40);

    Config {
        kernel_url,
        kernel_token,
        tenant,
        listen,
        tiers,
        default_tier,
        chunk_chars: legacy_chars,
        min_chunk,
    }
}

/// Chunking mode resolution per message.
/// Priority for chunked input is chunkChars, then chunkTier, then the default.
/// Passthrough: chunkTier:"off" or passthrough:true (alias).
/// Errors: INVALID_CHUNK_TIER / INVALID_CHUNK_CHARS / INVALID_PASSTHROUGH /
/// INVALID_OVERRIDE (HTTP 400 before kernel contact).
enum Mode {
    Tier(String, usize),
    Passthrough,
}

fn resolve_mode(cfg: &Config, msg: &serde_json::Value) -> Result<Mode, (u16, serde_json::Value)> {
    if !msg["content"]
        .as_str()
        .is_some_and(|x| !x.trim().is_empty())
    {
        return Err((400, serde_json::json!({"error":"CONTENT_REQUIRED"})));
    }
    for field in [
        "sessionId",
        "type",
        "timestamp",
        "sourceId",
        "idempotencyKey",
        "chunkTier",
    ] {
        if msg
            .get(field)
            .is_some_and(|v| v.as_str().is_none_or(|x| x.trim().is_empty()))
        {
            return Err((
                400,
                serde_json::json!({"error":"INVALID_FIELD","field":field}),
            ));
        }
    }
    // passthrough flags first — a non-bool value is a loud 400, never silent
    let off_tier = msg
        .get("chunkTier")
        .and_then(|v| v.as_str())
        .map(|s| s == "off")
        .unwrap_or(false);
    let passthrough_field = msg.get("passthrough");
    let passthrough_flag = passthrough_field.and_then(|v| v.as_bool());
    if passthrough_field.is_some() && passthrough_flag.is_none() {
        return Err((
            400,
            serde_json::json!({
                "error": "INVALID_PASSTHROUGH",
                "hint": "passthrough must be a boolean",
            }),
        ));
    }
    if off_tier || passthrough_flag == Some(true) {
        if msg.get("chunkChars").is_some() {
            return Err((
                400,
                serde_json::json!({
                    "error": "INVALID_OVERRIDE",
                    "hint": "passthrough cannot be combined with chunkChars",
                }),
            ));
        }
        return Ok(Mode::Passthrough);
    }
    // chunkChars wins (priority)
    if let Some(cc) = msg.get("chunkChars") {
        let n = cc.as_u64().or(None);
        match n {
            Some(n) if (80..=4000).contains(&n) => {
                return Ok(Mode::Tier("(override)".into(), n as usize))
            }
            _ => {
                return Err((
                    400,
                    serde_json::json!({
                        "error": "INVALID_CHUNK_CHARS",
                        "chunkChars": cc,
                        "hint": "chunkChars must be an integer from 80 to 4000",
                    }),
                ))
            }
        }
    }
    // chunkTier
    if let Some(t) = msg.get("chunkTier").and_then(|v| v.as_str()) {
        match cfg.tiers.iter().find(|tier| tier.name == t) {
            Some(tier) => return Ok(Mode::Tier(tier.name.clone(), tier.chars)),
            None => {
                return Err((
                    400,
                    serde_json::json!({
                        "error": "INVALID_CHUNK_TIER",
                        "tier": t,
                        "knownTiers": tier_names_with_off(cfg),
                        "hint": "use a known tier, chunkChars or off",
                    }),
                ))
            }
        }
    }
    // default tier
    let def = cfg
        .tiers
        .iter()
        .find(|t| t.name == cfg.default_tier)
        .unwrap_or(&cfg.tiers[0]);
    Ok(Mode::Tier(def.name.clone(), def.chars))
}

fn tier_names_with_off(cfg: &Config) -> Vec<String> {
    let mut v: Vec<String> = cfg.tiers.iter().map(|t| t.name.clone()).collect();
    v.push("off".into());
    v
}

/// Split on whitespace and keep long words intact.
fn chunk_text(text: &str, chunk_chars: usize, min_chunk: usize) -> Vec<String> {
    let t = text.trim();
    if t.chars().count() <= chunk_chars {
        return vec![t.to_string()];
    }
    let mut pieces: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut cur_len = 0usize;
    for word in t.split_inclusive(char::is_whitespace) {
        let wl = word.chars().count();
        if cur_len + wl > chunk_chars && !cur.trim().is_empty() {
            pieces.push(cur.trim().to_string());
            cur = String::new();
            cur_len = 0;
        }
        cur.push_str(word);
        cur_len += wl;
    }
    if !cur.trim().is_empty() {
        pieces.push(cur.trim().to_string());
    }
    let mut merged: Vec<String> = Vec::new();
    for p in pieces {
        match merged.last() {
            Some(_prev) if p.chars().count() < min_chunk && !merged.is_empty() => {
                let prev = merged.pop().unwrap();
                merged.push(format!("{} {}", prev, p));
            }
            _ => merged.push(p),
        }
    }
    merged
}

fn kernel_headers(cfg: &Config, json: bool) -> Vec<Header> {
    let mut h = vec![Header::from_bytes(&b"X-Tenant-ID"[..], cfg.tenant.as_bytes()).unwrap()];
    if let Some(ref tok) = cfg.kernel_token {
        h.push(Header::from_bytes(&b"x-umem-internal-token"[..], tok.as_bytes()).unwrap());
    }
    if json {
        h.push(Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..]).unwrap());
    }
    h
}

fn kernel_post(
    cfg: &Config,
    path: &str,
    body: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let resp = minreq::post(format!("{}{}", cfg.kernel_url, path))
        .with_headers(
            kernel_headers(cfg, true)
                .into_iter()
                .map(|h| (h.field.as_str().to_string(), h.value.as_str().to_string())),
        )
        .with_json(body)
        .map_err(|e| format!("kernel post {}: {}", path, e))?
        .with_timeout(120)
        .send()
        .map_err(|e| format!("kernel post {}: {}", path, e))?;
    checked_response(
        resp.status_code,
        resp.as_str().map_err(|_| "invalid kernel response")?,
    )
}

fn checked_response(status: i32, body: &str) -> Result<serde_json::Value, String> {
    if !(200..300).contains(&status) {
        return Err(format!("kernel HTTP {status}"));
    }
    let value: serde_json::Value = serde_json::from_str(body).map_err(|_| "invalid kernel JSON")?;
    if !value.is_object() || value["success"] == false || !value["error"].is_null() {
        return Err("kernel rejected request".into());
    }
    Ok(value)
}

fn kernel_session_start(cfg: &Config, session_id: &str) -> Result<serde_json::Value, String> {
    kernel_post(
        cfg,
        "/session/start",
        &serde_json::json!({"sessionId": session_id}),
    )
}

fn kernel_get(cfg: &Config, path: &str) -> Result<serde_json::Value, String> {
    let resp = minreq::get(format!("{}{}", cfg.kernel_url, path))
        .with_headers(
            kernel_headers(cfg, false)
                .into_iter()
                .map(|h| (h.field.as_str().to_string(), h.value.as_str().to_string())),
        )
        .with_timeout(60)
        .send()
        .map_err(|e| format!("kernel get {}: {}", path, e))?;
    checked_response(
        resp.status_code,
        resp.as_str().map_err(|_| "invalid kernel response")?,
    )
}

fn timestamp_of(t: std::time::SystemTime) -> String {
    // second-resolution RFC 3339 (kernel timestamp contract)
    let secs = t
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = secs / 86400;
    let rem = secs % 86400;
    let (h, m, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let (y, mo, d) = civil_from_days(days as i64);
    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z", y, mo, d, h, m, s)
}

fn now_rfc3339() -> String {
    timestamp_of(std::time::SystemTime::now())
}

/// Days → civil date (Howard Hinnant's algorithm, no external crate).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Preserve content and approved kernel fields without suffixes.
fn passthrough_body(msg: &serde_json::Value) -> serde_json::Value {
    // Pass only kernel-compatible fields through; control fields (chunkTier/
    // chunkChars/passthrough) are never sent to the kernel.
    let mut m = serde_json::json!({
        "sessionId": msg.get("sessionId").and_then(|v| v.as_str()).unwrap_or("unknown"),
        "type": msg.get("type").and_then(|v| v.as_str()).unwrap_or("user"),
        "content": msg.get("content").and_then(|v| v.as_str()).unwrap_or(""),
    });
    if let Some(ts) = msg.get("timestamp").and_then(|v| v.as_str()) {
        m["timestamp"] = serde_json::json!(ts);
    } else {
        m["timestamp"] = serde_json::json!(now_rfc3339());
    }
    if let Some(s) = msg.get("sourceId").and_then(|v| v.as_str()) {
        m["sourceId"] = serde_json::json!(s); // no :cN suffix in passthrough mode
    }
    if let Some(k) = msg.get("idempotencyKey").and_then(|v| v.as_str()) {
        m["idempotencyKey"] = serde_json::json!(k);
    }
    m
}

/// Keep the original timestamp and suffix supplied identifiers in write order.
fn build_chunks_mode(
    cfg: &Config,
    msg: &serde_json::Value,
    chars: usize,
) -> Vec<serde_json::Value> {
    let content = msg.get("content").and_then(|v| v.as_str()).unwrap_or("");
    let session_id = msg
        .get("sessionId")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");
    let ts_base = msg
        .get("timestamp")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(now_rfc3339);
    let mtype = msg.get("type").and_then(|v| v.as_str()).unwrap_or("user");
    let src = msg.get("sourceId").and_then(|v| v.as_str());
    let ikey = msg.get("idempotencyKey").and_then(|v| v.as_str());

    let pieces = chunk_text(content, chars, cfg.min_chunk);
    pieces
        .into_iter()
        .enumerate()
        .map(|(i, p)| {
            let mut m = serde_json::json!({
                "sessionId": session_id,
                "type": mtype,
                "content": p,
            });
            m["timestamp"] = serde_json::json!(ts_base);
            if let Some(s) = src {
                m["sourceId"] = serde_json::json!(format!("{}:c{}", s, i));
            }
            if let Some(k) = ikey {
                m["idempotencyKey"] = serde_json::json!(format!("{}:c{}", k, i));
            }
            m
        })
        .collect()
}

/// Ack metadata: mode/tier/chunkChars visible per message.
fn ack_meta(mode: &Mode, chars: usize, chunks: usize) -> serde_json::Value {
    match mode {
        Mode::Tier(name, _) => {
            serde_json::json!({"mode": "tier", "tier": name, "chunkChars": chars, "chunks": chunks})
        }
        Mode::Passthrough => serde_json::json!({"mode": "off", "chunks": 1}),
    }
}

fn main() {
    let cfg = load_config();
    println!("[chunker-sidecar] v0.2.0 start: listen={}, kernel={}, tenant={}, defaultTier={} ({}), minChunk={}, tiers=[{}]",
        cfg.listen, cfg.kernel_url, cfg.tenant, cfg.default_tier,
        cfg.tiers.iter().find(|t| t.name == cfg.default_tier).map(|t| t.chars).unwrap_or(cfg.chunk_chars),
        cfg.min_chunk,
        cfg.tiers.iter().map(|t| format!("{}:{}", t.name, t.chars)).collect::<Vec<_>>().join(", "));

    match kernel_get(&cfg, "/health") {
        Ok(h) => println!(
            "[chunker-sidecar] kernel health: {}",
            h.get("version").and_then(|v| v.as_str()).unwrap_or("?")
        ),
        Err(e) => eprintln!(
            "[chunker-sidecar] WARN kernel unavailable at startup: {}",
            e
        ),
    }

    let server = Server::http(&cfg.listen).expect("listen");
    for mut request in server.incoming_requests() {
        let method = request.method().to_string();
        let url = request.url().to_string();
        let (path, _query) = match url.split_once('?') {
            Some((p, q)) => (p.to_string(), q.to_string()),
            None => (url.clone(), String::new()),
        };
        let mut body_str = String::new();
        if std::io::Read::read_to_string(request.as_reader(), &mut body_str).is_err() {
            let _ = request.respond(json_resp(400, &serde_json::json!({"error":"INVALID_BODY"})));
            continue;
        }

        let resp_json: (u16, serde_json::Value) = match (method.as_str(), path.as_str()) {
            ("GET", "/health") => (
                200,
                serde_json::json!({
                    "service": "umem-chunker-sidecar", "version": env!("CARGO_PKG_VERSION"),
                    "status": "ok", "tenant": cfg.tenant,
                    "kernel": cfg.kernel_url,
                    "chunkChars": cfg.chunk_chars, // legacy field (default-tier value)
                    "tiers": cfg.tiers.iter().map(|t| serde_json::json!({"name": t.name, "chars": t.chars})).collect::<Vec<_>>(),
                    "defaultTier": cfg.default_tier,
                    "minChunk": cfg.min_chunk,
                }),
            ),
            ("GET", "/stats") => {
                let kstats = kernel_get(&cfg, "/stats").ok();
                (
                    200,
                    serde_json::json!({
                        "service": "umem-chunker-sidecar", "version": env!("CARGO_PKG_VERSION"),
                        "tenant": cfg.tenant,
                        "kernelStats": kstats,
                        "chunkChars": cfg.chunk_chars,
                        "tiers": cfg.tiers.iter().map(|t| serde_json::json!({"name": t.name, "chars": t.chars})).collect::<Vec<_>>(),
                        "defaultTier": cfg.default_tier,
                    }),
                )
            }
            ("POST", "/chunk/preview") => {
                match serde_json::from_str::<serde_json::Value>(&body_str) {
                    Ok(b) => {
                        let one = if b.get("messages").is_some() {
                            b.get("messages")
                                .unwrap()
                                .as_array()
                                .cloned()
                                .unwrap_or_default()
                        } else {
                            vec![b]
                        };
                        // preview: resolve mode per message; errors are 400 before any write
                        if one.is_empty() {
                            let _ = request.respond(json_resp(
                                400,
                                &serde_json::json!({"error":"MESSAGES_REQUIRED"}),
                            ));
                            continue;
                        }
                        let mut previews = Vec::new();
                        let mut fail: Option<(u16, serde_json::Value)> = None;
                        for m in &one {
                            match resolve_mode(&cfg, m) {
                                Ok(Mode::Tier(name, chars)) => {
                                    previews.push(serde_json::json!({
                                        "original": m,
                                        "meta": {"mode": "tier", "tier": name, "chunkChars": chars},
                                        "chunks": build_chunks_mode(&cfg, m, chars),
                                    }));
                                }
                                Ok(Mode::Passthrough) => {
                                    previews.push(serde_json::json!({
                                        "original": m,
                                        "meta": {"mode": "off"},
                                        "chunks": [passthrough_body(m)],
                                    }));
                                }
                                Err(e) => {
                                    fail = Some(e);
                                    break;
                                }
                            }
                        }
                        match fail {
                            Some((code, err)) => (code, err),
                            None => (200, serde_json::json!({"previews": previews})),
                        }
                    }
                    Err(e) => (
                        400,
                        serde_json::json!({"error": format!("invalid JSON: {}", e)}),
                    ),
                }
            }
            ("POST", "/message") => {
                match serde_json::from_str::<serde_json::Value>(&body_str) {
                    Ok(b) => {
                        let session_id = b
                            .get("sessionId")
                            .and_then(|v| v.as_str())
                            .unwrap_or("unknown")
                            .to_string();
                        // mode errors are 400 before kernel contact
                        let mode = match resolve_mode(&cfg, &b) {
                            Ok(m) => m,
                            Err((code, err)) => {
                                let _ = request.respond(json_resp(code, &err));
                                continue;
                            }
                        };
                        let (chunks, meta) = match &mode {
                            Mode::Tier(_, chars) => {
                                let cs = build_chunks_mode(&cfg, &b, *chars);
                                let m = ack_meta(&mode, *chars, cs.len());
                                (cs, m)
                            }
                            Mode::Passthrough => {
                                let pb = passthrough_body(&b);
                                (vec![pb], ack_meta(&mode, 0, 1))
                            }
                        };
                        let mut acks = Vec::new();
                        let mut fail = None;
                        if let Err(e) = kernel_session_start(&cfg, &session_id) {
                            fail = Some(format!("session/start: {}", e));
                        }
                        if fail.is_none() {
                            for c in &chunks {
                                match kernel_post(&cfg, "/message", c) {
                                    Ok(a) => acks.push(a),
                                    Err(e) => {
                                        fail = Some(e);
                                        break;
                                    }
                                }
                            }
                        }
                        match fail {
                            Some(e) => (
                                502,
                                serde_json::json!({"success": false, "error": e, "acked": acks.len(), "chunks": chunks.len(), "tenant": cfg.tenant}),
                            ),
                            None => (
                                200,
                                serde_json::json!({"success": true, "chunks": chunks.len(), "acks": acks, "meta": meta, "tenant": cfg.tenant}),
                            ),
                        }
                    }
                    Err(e) => (
                        400,
                        serde_json::json!({"error": format!("invalid JSON: {}", e)}),
                    ),
                }
            }
            ("POST", "/message/batch") => {
                match serde_json::from_str::<serde_json::Value>(&body_str) {
                    Ok(b) => {
                        let src_list = b
                            .get("messages")
                            .and_then(|v| v.as_array())
                            .cloned()
                            .unwrap_or_default();
                        // batch validation before kernel contact (atomic)
                        if src_list.is_empty() {
                            let _ = request.respond(json_resp(
                                400,
                                &serde_json::json!({"error":"MESSAGES_REQUIRED"}),
                            ));
                            continue;
                        }
                        let mut all_chunks = Vec::new();
                        let mut plan = Vec::new();
                        let mut fail: Option<(u16, serde_json::Value)> = None;
                        for m in &src_list {
                            match resolve_mode(&cfg, m) {
                                Ok(Mode::Tier(name, chars)) => {
                                    let cs = build_chunks_mode(&cfg, m, chars);
                                    plan.push(ack_meta(&Mode::Tier(name, chars), chars, cs.len()));
                                    all_chunks.extend(cs);
                                }
                                Ok(Mode::Passthrough) => {
                                    plan.push(ack_meta(&Mode::Passthrough, 0, 1));
                                    all_chunks.push(passthrough_body(m));
                                }
                                Err((code, err)) => {
                                    fail = Some((code, err));
                                    break;
                                }
                            }
                        }
                        if let Some((code, err)) = fail {
                            (code, err)
                        } else {
                            let mut sessions: Vec<String> = src_list
                                .iter()
                                .map(|m| {
                                    m.get("sessionId")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("unknown")
                                        .to_string()
                                })
                                .collect();
                            sessions.sort();
                            sessions.dedup();
                            let mut sess_err = None;
                            for s in &sessions {
                                if let Err(e) = kernel_session_start(&cfg, s) {
                                    sess_err = Some(format!("session/start {}: {}", s, e));
                                    break;
                                }
                            }
                            match sess_err {
                                Some(e) => (
                                    502,
                                    serde_json::json!({"success": false, "error": e, "tenant": cfg.tenant}),
                                ),
                                None => match kernel_post(
                                    &cfg,
                                    "/message/batch",
                                    &serde_json::json!({"messages": all_chunks}),
                                ) {
                                    Ok(r) => {
                                        let processed = r
                                            .get("processed")
                                            .and_then(|v| v.as_u64())
                                            .unwrap_or(0)
                                            as usize;
                                        let failed =
                                            r.get("failed").and_then(|v| v.as_u64()).unwrap_or(0)
                                                as usize;
                                        let ok = processed == all_chunks.len()
                                            && r["failed"].as_u64() == Some(0);
                                        let code = if ok { 200 } else { 502 };
                                        (
                                            code,
                                            serde_json::json!({"success": ok, "sourceMessages": src_list.len(), "kernelMessages": all_chunks.len(), "processed": processed, "failed": failed, "plan": plan, "kernel": r, "tenant": cfg.tenant}),
                                        )
                                    }
                                    Err(e) => (
                                        502,
                                        serde_json::json!({"success": false, "error": e, "tenant": cfg.tenant}),
                                    ),
                                },
                            }
                        }
                    }
                    Err(e) => (
                        400,
                        serde_json::json!({"error": format!("invalid JSON: {}", e)}),
                    ),
                }
            }
            _ => (
                404,
                serde_json::json!({"error": format!("unknown: {} {}", method, path)}),
            ),
        };

        let (code, obj) = resp_json;
        let body = serde_json::to_string(&obj).unwrap();
        let _ = request.respond(
            Response::from_string(body)
                .with_status_code(code)
                .with_header(
                    Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..]).unwrap(),
                ),
        );
    }
}

fn json_resp(code: u16, obj: &serde_json::Value) -> Response<std::io::Cursor<Vec<u8>>> {
    let body = serde_json::to_string(obj).unwrap();
    Response::from_string(body)
        .with_status_code(code)
        .with_header(Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..]).unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn config() -> Config {
        Config {
            kernel_url: String::new(),
            kernel_token: None,
            tenant: "test".into(),
            listen: String::new(),
            tiers: parse_tiers("small:300,large:1200").unwrap(),
            default_tier: "small".into(),
            chunk_chars: 300,
            min_chunk: 40,
        }
    }
    #[test]
    fn invalid_inputs_fail_before_writing() {
        let cfg = config();
        for m in [
            json!({}),
            json!({"content":"  "}),
            json!({"content":"a","chunkTier":3}),
            json!({"content":"a","chunkChars":79}),
            json!({"content":"a","passthrough":true,"chunkChars":80}),
            json!({"content":"a","passthrough":"true"}),
        ] {
            assert!(matches!(resolve_mode(&cfg, &m), Err((400, _))))
        }
        assert!(parse_tiers("dup:300,dup:300").is_err());
        assert!(parse_tiers("off:300").is_err());
    }
    #[test]
    fn override_wins() {
        assert!(matches!(
            resolve_mode(
                &config(),
                &json!({"content":"a","chunkChars":91,"chunkTier":"large"})
            ),
            Ok(Mode::Tier(_, 91))
        ));
    }
    #[test]
    fn stable_keys_and_timestamps() {
        let m = json!({"content":"one two ".repeat(120),"sourceId":"s","timestamp":"2026-12-19T13:00:00Z","idempotencyKey":"k"});
        let parts = build_chunks_mode(&config(), &m, 100);
        assert!(parts.len() > 1);
        assert_eq!(parts, build_chunks_mode(&config(), &m, 100));
        for (i, c) in parts.iter().enumerate() {
            assert_eq!(c["timestamp"], m["timestamp"]);
            assert_eq!(c["sourceId"], format!("s:c{i}"));
            assert_eq!(c["idempotencyKey"], format!("k:c{i}"))
        }
    }
    #[test]
    fn passthrough_preserves_content() {
        let m = json!({"content":"  abc\r\n","custom":3,"chunkTier":"off"});
        let p = passthrough_body(&m);
        assert_eq!(p["content"], m["content"]);
        assert!(p.get("custom").is_none());
        assert!(p.get("chunkTier").is_none());
    }
    #[test]
    fn upstream_errors_are_not_receipts() {
        for (code, body) in [
            (400, "{}"),
            (500, "{}"),
            (200, "null"),
            (200, "invalid"),
            (200, r#"{"success":false}"#),
            (200, r#"{"error":"rejected"}"#),
        ] {
            assert!(checked_response(code, body).is_err());
        }
        assert!(checked_response(200, r#"{"success":true}"#).is_ok());
    }
    #[test]
    fn timestamps_are_utc() {
        assert_eq!(timestamp_of(std::time::UNIX_EPOCH), "1970-01-01T00:00:00Z");
        assert_eq!(
            timestamp_of(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1709164801)),
            "2024-02-29T00:00:01Z"
        );
    }
}
