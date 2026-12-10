// Dashboard local de uso do Antigravity / Gemini CLI.
// Segue o mesmo contrato JSON de `usage_dashboard.rs` (Dashboard Claude), lendo
// os transcripts locais gravados pelo `agy` em:
//   ~/.gemini/antigravity-cli/brain/<id>/.system_generated/logs/transcript.jsonl
// O projeto de cada conversa (nome da pasta) vem do `history.jsonl` do agy, que
// grava o `workspace` por `conversationId` (o `<id>` acima).
// Exposto ao frontend pelo comando Tauri `get_gemini_stats` (e pelo servidor HTTP
// somente leitura em `http_server.rs`).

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

#[derive(Debug, Clone, Default, Serialize)]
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

#[derive(Debug, Clone, Default, Serialize)]
struct ProjStats {
    msgs: u64,
    tokens: u64,
}

#[derive(Debug, Clone, Default)]
struct FileAgg {
    days: HashMap<String, DayStats>,
    first_ts: Option<String>,
}

struct CacheEntry {
    mtime: SystemTime,
    size: u64,
    agg: FileAgg,
}

static FILE_CACHE: LazyLock<Mutex<HashMap<PathBuf, CacheEntry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn brain_dir() -> Option<PathBuf> {
    dirs::home_dir().map(|home| home.join(".gemini").join("antigravity-cli").join("brain"))
}

fn local_date(ts: &str) -> Option<String> {
    DateTime::parse_from_rfc3339(ts)
        .ok()
        .map(|value| value.with_timezone(&Local).format("%Y-%m-%d").to_string())
}

fn parse_transcript(text: &str) -> FileAgg {
    let mut agg = FileAgg::default();

    for line in text.lines() {
        if line.is_empty() {
            continue;
        }
        let Ok(o) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let kind = o.get("type").and_then(Value::as_str).unwrap_or("");
        if kind != "USER_INPUT" && kind != "PLANNER_RESPONSE" {
            continue;
        }
        let Some(ts) = o.get("created_at").and_then(Value::as_str) else {
            continue;
        };
        let Some(date) = local_date(ts) else {
            continue;
        };

        if kind == "USER_INPUT" {
            let source = o.get("source").and_then(Value::as_str).unwrap_or("");
            if source == "USER_EXPLICIT" || source.is_empty() {
                match &mut agg.first_ts {
                    Some(current) if ts < current.as_str() => *current = ts.to_string(),
                    None => agg.first_ts = Some(ts.to_string()),
                    _ => {}
                }
                let day = agg.days.entry(date).or_default();
                day.msgs += 1;
                day.user_msgs += 1;
            }
            continue;
        }

        match &mut agg.first_ts {
            Some(current) if ts < current.as_str() => *current = ts.to_string(),
            None => agg.first_ts = Some(ts.to_string()),
            _ => {}
        }

        // PLANNER_RESPONSE: turno do modelo com tokens e tool_calls.
        let day = agg.days.entry(date).or_default();
        day.msgs += 1;
        if let Some(calls) = o.get("tool_calls").and_then(Value::as_array) {
            for call in calls {
                day.tools += 1;
                if let Some(name) = call.get("name").and_then(Value::as_str) {
                    if !name.is_empty() {
                        *day.tools_by_name.entry(name.to_string()).or_default() += 1;
                    }
                }
            }
        }

        let input = o.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
        let out = o.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
        let cache_read = o
            .get("cache_read_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if input > 0 || out > 0 || cache_read > 0 {
            let model = o
                .get("model")
                .and_then(Value::as_str)
                .filter(|m| !m.is_empty())
                .unwrap_or("gemini")
                .to_string();
            let totals = day.models.entry(model).or_default();
            totals.input += input;
            totals.out += out;
            totals.cache_read += cache_read;
        }
    }

    agg
}

/// Id da conversa (pasta em `brain/`) de um transcript
/// `brain/<id>/.system_generated/logs/transcript.jsonl`.
fn conversa_do_transcript(path: &Path) -> Option<String> {
    Some(
        path.parent()?
            .parent()?
            .parent()?
            .file_name()?
            .to_string_lossy()
            .to_string(),
    )
}

/// Pasta (nome) de cada conversa, pelo `history.jsonl` ao lado de `brain/`. Vale a
/// ultima entrada de cada conversa.
fn projetos_das_conversas(brain: &Path) -> HashMap<String, String> {
    let mut mapa = HashMap::new();
    let Some(raiz) = brain.parent() else {
        return mapa;
    };
    let Ok(conteudo) = fs::read_to_string(raiz.join("history.jsonl")) else {
        return mapa;
    };
    for linha in conteudo.lines() {
        let Ok(o) = serde_json::from_str::<Value>(linha) else {
            continue;
        };
        let id = o.get("conversationId").and_then(Value::as_str);
        let pasta = o
            .get("workspace")
            .and_then(Value::as_str)
            .and_then(crate::tokens_projeto::nome_da_pasta);
        if let (Some(id), Some(pasta)) = (id, pasta) {
            mapa.insert(id.to_string(), pasta);
        }
    }
    mapa
}

fn list_transcript_files(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let Ok(entries) = fs::read_dir(root) else {
        return files;
    };
    for entry in entries.flatten() {
        let path = entry
            .path()
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl");
        if path.is_file() {
            files.push(path);
        }
    }
    files
}

fn collect_from_dir(root: &Path) -> Value {
    let started = Instant::now();
    let files = list_transcript_files(root);
    let mut reparsed = 0usize;

    {
        let mut cache = FILE_CACHE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for path in &files {
            let Ok(meta) = fs::metadata(path) else {
                continue;
            };
            let Ok(mtime) = meta.modified() else {
                continue;
            };
            let size = meta.len();
            let unchanged = cache
                .get(path)
                .is_some_and(|entry| entry.mtime == mtime && entry.size == size);
            if unchanged {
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
                    agg: parse_transcript(&text),
                },
            );
            reparsed += 1;
        }
        cache.retain(|path, _| files.contains(path));
    }

    let projetos = projetos_das_conversas(root);
    let mut days: HashMap<String, DayStats> = HashMap::new();
    let mut sessions: Vec<Value> = Vec::new();
    let mut hour_counts: HashMap<String, u64> = HashMap::new();
    let mut first_session_date: Option<String> = None;

    {
        let cache = FILE_CACHE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for path in &files {
            let Some(entry) = cache.get(path) else {
                continue;
            };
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
                if let Some(proj) = conversa_do_transcript(path).and_then(|id| projetos.get(&id)) {
                    let acc = day.projects.entry(proj.clone()).or_default();
                    acc.msgs += src.msgs;
                    acc.tokens += src.models.values().map(|m| m.input + m.out).sum::<u64>();
                }
            }
            if let Some(ts) = &entry.agg.first_ts {
                if let Some(date) = local_date(ts) {
                    let hour = DateTime::parse_from_rfc3339(ts)
                        .map(|value| value.with_timezone(&Local).hour())
                        .unwrap_or(0);
                    days.entry(date.clone()).or_default().sessions += 1;
                    *hour_counts.entry(hour.to_string()).or_default() += 1;
                    sessions.push(json!({ "date": date, "hour": hour }));
                    match &mut first_session_date {
                        Some(current) if date < *current => *current = date,
                        None => first_session_date = Some(date),
                        _ => {}
                    }
                }
            }
        }
    }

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
        "generatedAt": chrono::Utc::now().to_rfc3339(),
        "days": days_arr,
        "sessions": sessions,
        "hourCounts": hour_counts,
        "firstSessionDate": first_session_date,
        "files": files.len(),
        "reparsed": reparsed,
        "parseMs": started.elapsed().as_millis(),
    })
}

pub(crate) fn collect_stats() -> Value {
    let Some(root) = brain_dir() else {
        return json!({ "error": "Não foi possível localizar a pasta do usuário." });
    };
    collect_from_dir(&root)
}

#[tauri::command]
pub async fn get_gemini_stats() -> Value {
    tauri::async_runtime::spawn_blocking(collect_stats)
        .await
        .unwrap_or_else(|e| json!({ "error": format!("falha ao coletar stats do Gemini: {e}") }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_transcript_agrega_mensagens_tokens_e_ferramentas() {
        let sample = concat!(
            r#"{"source":"USER_EXPLICIT","type":"USER_INPUT","created_at":"2026-12-04T13:51:00Z","content":"oi"}"#,
            "\n",
            r#"{"source":"MODEL","type":"PLANNER_RESPONSE","created_at":"2026-12-04T13:51:05Z","model":"gemini-4-neon-medium","input_tokens":1000,"cache_read_tokens":500,"output_tokens":200,"tool_calls":[{"name":"read_file"},{"name":"run_command"}]}"#,
            "\n",
            r#"{"source":"MODEL","type":"GENERIC","created_at":"2026-12-04T13:51:06Z","content":"ignored"}"#,
            "\n"
        );
        let agg = parse_transcript(sample);
        assert_eq!(agg.first_ts.as_deref(), Some("2026-12-04T13:51:00Z"));
        assert_eq!(agg.days.len(), 1);
        let day = agg.days.values().next().unwrap();
        assert_eq!(day.msgs, 2);
        assert_eq!(day.user_msgs, 1);
        assert_eq!(day.tools, 2);
        assert_eq!(day.tools_by_name.get("read_file"), Some(&1));
        assert_eq!(day.tools_by_name.get("run_command"), Some(&1));
        let model = day.models.get("gemini-4-neon-medium").unwrap();
        assert_eq!(model.input, 1000);
        assert_eq!(model.cache_read, 500);
        assert_eq!(model.out, 200);
    }

    #[test]
    fn collect_from_dir_le_transcripts_em_subpastas() {
        let dir = std::env::temp_dir().join(format!("ai-usage-gemini-dash-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let log_dir = dir.join("conv-1").join(".system_generated").join("logs");
        fs::create_dir_all(&log_dir).unwrap();
        fs::write(
            log_dir.join("transcript.jsonl"),
            r#"{"source":"USER_EXPLICIT","type":"USER_INPUT","created_at":"2026-12-04T13:51:00Z"}
{"source":"MODEL","type":"PLANNER_RESPONSE","created_at":"2026-12-04T13:51:05Z","model":"gemini-4-neon","input_tokens":42,"cache_read_tokens":0,"output_tokens":8,"tool_calls":[]}"#,
        )
        .unwrap();

        let stats = collect_from_dir(&dir);
        assert_eq!(stats["files"], 1);
        assert_eq!(stats["days"].as_array().unwrap().len(), 1);
        assert_eq!(stats["sessions"].as_array().unwrap().len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }
}
