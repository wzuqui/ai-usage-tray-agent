// Dashboard local de uso do Codex CLI, no mesmo contrato JSON de
// `usage_dashboard.rs` (Dashboard Claude) e `gemini_dashboard.rs`, lendo os
// rollouts que o Codex grava em:
//   ~/.codex/sessions/AAAA/MM/DD/rollout-*.jsonl
//
// - Sessao: um arquivo (o `session_meta` traz o inicio, a pasta e a conta).
// - Conta: `creator_account_id` do `session_meta` (o mesmo `account_id` do login).
// - Projeto: nome da pasta onde a sessao comecou (o `cwd` do `session_meta`).
// - Mensagens: eventos `item_completed` de `UserMessage` e `AgentMessage`.
// - Ferramentas: `function_call`, `custom_tool_call`, `local_shell_call` e
//   `web_search_call` dos `response_item`.
// - Tokens: os `token_count` trazem o total ACUMULADO da sessao; cada um conta a
//   diferenca para o anterior, no modelo do `turn_context` vigente. A entrada nao
//   inclui o cache (o `input_tokens` do Codex inclui, entao ele e' descontado).
//
// So' cobre o uso desta maquina, como os dashboards do Claude e do Gemini.

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
    time::{Instant, SystemTime},
};

use chrono::{DateTime, Local, Timelike};
use serde::Serialize;
use serde_json::{json, Value};

#[derive(Debug, Clone, Copy, Default, Serialize)]
struct ModelTotals {
    #[serde(rename = "in")]
    input: u64,
    out: u64,
    #[serde(rename = "cacheRead")]
    cache_read: u64,
    #[serde(rename = "cacheCreate")]
    cache_create: u64,
}

#[derive(Debug, Clone, Default, Serialize)]
struct ProjStats {
    msgs: u64,
    tokens: u64,
}

#[derive(Debug, Clone, Default, Serialize)]
struct DayStats {
    msgs: u64,
    #[serde(rename = "userMsgs")]
    user_msgs: u64,
    tools: u64,
    sessions: u64,
    models: HashMap<String, ModelTotals>,
    #[serde(rename = "toolsByName")]
    tools_by_name: HashMap<String, u64>,
    projects: HashMap<String, ProjStats>,
}

#[derive(Debug, Clone, Default)]
struct FileAgg {
    days: HashMap<String, DayStats>,
    /// Inicio da sessao (timestamp do `session_meta`, senao da primeira linha).
    first_ts: Option<String>,
    /// `account_id` da conta dona da sessao.
    owner: Option<String>,
}

struct CacheEntry {
    mtime: SystemTime,
    size: u64,
    agg: FileAgg,
}

static FILE_CACHE: LazyLock<Mutex<HashMap<PathBuf, CacheEntry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn sessions_dir() -> Option<PathBuf> {
    dirs::home_dir().map(|home| home.join(".codex").join("sessions"))
}

fn local_date(ts: &str) -> Option<String> {
    DateTime::parse_from_rfc3339(ts)
        .ok()
        .map(|value| value.with_timezone(&Local).format("%Y-%m-%d").to_string())
}

fn num(o: &Value, campo: &str) -> u64 {
    o.get(campo).and_then(Value::as_u64).unwrap_or(0)
}

/// Nome da ferramenta de um `response_item`, se ele for uma chamada.
fn ferramenta(payload: &Value) -> Option<String> {
    let nome = || {
        payload
            .get("name")
            .and_then(Value::as_str)
            .filter(|n| !n.is_empty())
            .map(str::to_string)
    };
    match payload.get("type").and_then(Value::as_str)? {
        "function_call" | "custom_tool_call" => nome(),
        "local_shell_call" => Some("shell".to_string()),
        "web_search_call" => Some("web_search".to_string()),
        _ => None,
    }
}

fn parse_rollout(text: &str) -> FileAgg {
    let mut agg = FileAgg::default();
    let mut proj: Option<String> = None;
    let mut modelo: Option<String> = None;
    // Ultimo total acumulado (entrada sem cache, saida, cache lido, cache gravado).
    let mut anterior = ModelTotals::default();

    for line in text.lines() {
        if line.is_empty() {
            continue;
        }
        let Ok(o) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(ts) = o.get("timestamp").and_then(Value::as_str) else {
            continue;
        };
        if agg.first_ts.is_none() {
            agg.first_ts = Some(ts.to_string());
        }
        let Some(payload) = o.get("payload") else {
            continue;
        };
        match o.get("type").and_then(Value::as_str).unwrap_or("") {
            "session_meta" => {
                if let Some(inicio) = payload.get("timestamp").and_then(Value::as_str) {
                    agg.first_ts = Some(inicio.to_string());
                }
                if proj.is_none() {
                    proj = payload
                        .get("cwd")
                        .and_then(Value::as_str)
                        .and_then(crate::tokens_projeto::nome_da_pasta);
                }
                if let Some(conta) = payload.get("creator_account_id").and_then(Value::as_str) {
                    agg.owner = Some(conta.to_string());
                }
            }
            "turn_context" => {
                if proj.is_none() {
                    proj = payload
                        .get("cwd")
                        .and_then(Value::as_str)
                        .and_then(crate::tokens_projeto::nome_da_pasta);
                }
                if let Some(m) = payload.get("model").and_then(Value::as_str) {
                    modelo = Some(m.to_string());
                }
            }
            "response_item" => {
                let Some(nome) = ferramenta(payload) else {
                    continue;
                };
                let Some(date) = local_date(ts) else {
                    continue;
                };
                let day = agg.days.entry(date).or_default();
                day.tools += 1;
                *day.tools_by_name.entry(nome).or_default() += 1;
            }
            "event_msg" => {
                let Some(date) = local_date(ts) else {
                    continue;
                };
                match payload.get("type").and_then(Value::as_str).unwrap_or("") {
                    "item_completed" => {
                        let tipo = payload
                            .get("item")
                            .and_then(|i| i.get("type"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        if tipo != "UserMessage" && tipo != "AgentMessage" {
                            continue;
                        }
                        let day = agg.days.entry(date).or_default();
                        day.msgs += 1;
                        if tipo == "UserMessage" {
                            day.user_msgs += 1;
                        }
                        if let Some(p) = &proj {
                            day.projects.entry(p.clone()).or_default().msgs += 1;
                        }
                    }
                    "token_count" => {
                        let Some(uso) =
                            payload.get("info").and_then(|i| i.get("total_token_usage"))
                        else {
                            continue;
                        };
                        let cache_read = num(uso, "cached_input_tokens");
                        let cache_create = num(uso, "cache_write_input_tokens");
                        let total = ModelTotals {
                            input: num(uso, "input_tokens")
                                .saturating_sub(cache_read + cache_create),
                            out: num(uso, "output_tokens"),
                            cache_read,
                            cache_create,
                        };
                        // Total menor que o anterior: o acumulado recomecou.
                        let base = if total.input + total.out < anterior.input + anterior.out {
                            ModelTotals::default()
                        } else {
                            anterior
                        };
                        anterior = total;
                        let delta = ModelTotals {
                            input: total.input.saturating_sub(base.input),
                            out: total.out.saturating_sub(base.out),
                            cache_read: total.cache_read.saturating_sub(base.cache_read),
                            cache_create: total.cache_create.saturating_sub(base.cache_create),
                        };
                        if delta.input + delta.out + delta.cache_read + delta.cache_create == 0 {
                            continue;
                        }
                        let day = agg.days.entry(date).or_default();
                        let nome = modelo.clone().unwrap_or_else(|| "codex".to_string());
                        let m = day.models.entry(nome).or_default();
                        m.input += delta.input;
                        m.out += delta.out;
                        m.cache_read += delta.cache_read;
                        m.cache_create += delta.cache_create;
                        if let Some(p) = &proj {
                            day.projects.entry(p.clone()).or_default().tokens +=
                                delta.input + delta.out;
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
    agg
}

fn list_jsonl_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            list_jsonl_files(&path, out);
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("jsonl") {
            out.push(path);
        }
    }
}

fn collect_from_dir(root: &Path, conta: Option<&str>) -> Value {
    let started = Instant::now();
    let mut files = Vec::new();
    list_jsonl_files(root, &mut files);
    let mut reparsed = 0usize;

    let mut cache = FILE_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    for path in &files {
        let Ok(meta) = fs::metadata(path) else {
            continue;
        };
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let size = meta.len();
        let fresh = cache
            .get(path)
            .is_some_and(|entry| entry.mtime == mtime && entry.size == size);
        if fresh {
            continue;
        }
        let Ok(text) = fs::read_to_string(path) else {
            continue;
        };
        cache.insert(
            path.clone(),
            CacheEntry {
                mtime,
                size,
                agg: parse_rollout(&text),
            },
        );
        reparsed += 1;
    }
    cache.retain(|path, _| files.contains(path));

    let mut days: HashMap<String, DayStats> = HashMap::new();
    let mut sessions: Vec<Value> = Vec::new();
    for path in &files {
        let Some(entry) = cache.get(path) else {
            continue;
        };
        if let Some(conta) = conta {
            if entry.agg.owner.as_deref() != Some(conta) {
                continue;
            }
        }
        for (date, src) in &entry.agg.days {
            let day = days.entry(date.clone()).or_default();
            day.msgs += src.msgs;
            day.user_msgs += src.user_msgs;
            day.tools += src.tools;
            for (model, totals) in &src.models {
                let acc = day.models.entry(model.clone()).or_default();
                acc.input += totals.input;
                acc.out += totals.out;
                acc.cache_read += totals.cache_read;
                acc.cache_create += totals.cache_create;
            }
            for (name, count) in &src.tools_by_name {
                *day.tools_by_name.entry(name.clone()).or_default() += count;
            }
            for (name, proj) in &src.projects {
                let acc = day.projects.entry(name.clone()).or_default();
                acc.msgs += proj.msgs;
                acc.tokens += proj.tokens;
            }
        }
        // Sessao sem nenhuma atividade (aberta e fechada) nao conta.
        if entry.agg.days.is_empty() {
            continue;
        }
        if let Some(ts) = &entry.agg.first_ts {
            if let Some(date) = local_date(ts) {
                let hour = DateTime::parse_from_rfc3339(ts)
                    .map(|value| value.with_timezone(&Local).hour())
                    .unwrap_or(0);
                days.entry(date.clone()).or_default().sessions += 1;
                sessions.push(json!({ "date": date, "hour": hour }));
            }
        }
    }
    drop(cache);

    let mut days_arr: Vec<Value> = days
        .into_iter()
        .map(|(date, day)| {
            let mut value = serde_json::to_value(&day).unwrap_or_else(|_| json!({}));
            value["date"] = Value::String(date);
            value
        })
        .collect();
    days_arr.sort_by(|a, b| {
        a["date"]
            .as_str()
            .unwrap_or("")
            .cmp(b["date"].as_str().unwrap_or(""))
    });

    json!({
        "generatedAt": Local::now().to_rfc3339(),
        "days": days_arr,
        "sessions": sessions,
        "files": files.len(),
        "reparsed": reparsed,
        "parseMs": started.elapsed().as_millis() as u64,
    })
}

/// Estatisticas locais do Codex CLI. `conta` filtra pelo `account_id` da conta
/// dona de cada sessao (`None` = todas).
pub(crate) fn collect_stats(conta: Option<&str>) -> Value {
    let Some(root) = sessions_dir() else {
        return json!({ "error": "Não foi possível localizar a pasta do usuário." });
    };
    collect_from_dir(&root, conta)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn linha(v: Value) -> String {
        v.to_string()
    }

    fn rollout(conta: &str, cwd: &str) -> String {
        [
            linha(
                json!({"timestamp":"2026-12-05T10:00:00Z","type":"session_meta","payload":{
                "timestamp":"2026-12-05T10:00:00Z","cwd":cwd,"creator_account_id":conta}}),
            ),
            linha(
                json!({"timestamp":"2026-12-05T10:00:01Z","type":"turn_context","payload":{
                "cwd":cwd,"model":"gpt-6.2-sol"}}),
            ),
            linha(
                json!({"timestamp":"2026-12-05T10:00:02Z","type":"event_msg","payload":{
                "type":"item_completed","item":{"type":"UserMessage"}}}),
            ),
            linha(
                json!({"timestamp":"2026-12-05T10:00:03Z","type":"response_item","payload":{
                "type":"custom_tool_call","name":"exec"}}),
            ),
            linha(
                json!({"timestamp":"2026-12-05T10:00:04Z","type":"response_item","payload":{
                "type":"function_call","name":"wait"}}),
            ),
            linha(
                json!({"timestamp":"2026-12-05T10:00:05Z","type":"event_msg","payload":{
                "type":"token_count","info":{"total_token_usage":{"input_tokens":1000,
                "cached_input_tokens":400,"cache_write_input_tokens":0,"output_tokens":50}}}}),
            ),
            linha(
                json!({"timestamp":"2026-12-05T10:00:06Z","type":"event_msg","payload":{
                "type":"token_count","info":{"total_token_usage":{"input_tokens":1500,
                "cached_input_tokens":900,"cache_write_input_tokens":0,"output_tokens":80}}}}),
            ),
            linha(
                json!({"timestamp":"2026-12-05T10:00:07Z","type":"event_msg","payload":{
                "type":"item_completed","item":{"type":"AgentMessage"}}}),
            ),
        ]
        .join("\n")
    }

    #[test]
    fn parse_rollout_agrega_tokens_ferramentas_projeto_e_conta() {
        let agg = parse_rollout(&rollout("acc-1", "/home/eu/api"));
        assert_eq!(agg.owner.as_deref(), Some("acc-1"));
        let day = agg.days.values().next().expect("um dia");
        assert_eq!(day.msgs, 2);
        assert_eq!(day.user_msgs, 1);
        assert_eq!(day.tools, 2);
        assert_eq!(day.tools_by_name["exec"], 1);
        let m = day.models["gpt-6.2-sol"];
        assert_eq!((m.input, m.out, m.cache_read), (600, 80, 900));
        assert_eq!(day.projects["api"].tokens, 680);
        assert_eq!(day.projects["api"].msgs, 2);
    }

    #[test]
    fn collect_filtra_pela_conta() {
        let dir = std::env::temp_dir().join(format!("codex-local-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let pasta = dir.join("2026").join("12").join("05");
        fs::create_dir_all(&pasta).unwrap();
        fs::write(pasta.join("rollout-a.jsonl"), rollout("acc-1", "/p/api")).unwrap();
        fs::write(pasta.join("rollout-b.jsonl"), rollout("acc-2", "/p/web")).unwrap();

        let todas = collect_from_dir(&dir, None);
        assert_eq!(todas["sessions"].as_array().unwrap().len(), 2);
        let so_uma = collect_from_dir(&dir, Some("acc-2"));
        assert_eq!(so_uma["sessions"].as_array().unwrap().len(), 1);
        let projetos = &so_uma["days"][0]["projects"];
        assert!(projetos.get("web").is_some());
        assert!(projetos.get("api").is_none());
        let _ = fs::remove_dir_all(&dir);
    }
}
