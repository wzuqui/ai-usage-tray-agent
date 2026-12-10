// Leitor dos transcripts locais do Antigravity / Gemini CLI para o Dashboard
// Gemini, no mesmo formato de eventos do leitor do Claude (`usage_dashboard.rs`).
// Os transcripts ficam em:
//   ~/.gemini/antigravity-cli/brain/<id>/.system_generated/logs/transcript.jsonl
// O projeto de cada conversa (nome da pasta) vem do `history.jsonl` do agy, que
// grava o `workspace` por `conversationId` (o `<id>` acima). O app so' tem uma
// conta Gemini, entao os eventos nao levam conta.
// Quem grava no banco e consulta por periodo e' `metricas.rs`.

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
};

use serde_json::Value;

use crate::metricas::{ms_de_iso, Evento, Leitura, Sessao, Tipo, Tokens4};

/// Pasta das conversas (`~/.gemini/antigravity-cli/brain`).
pub(crate) fn pasta() -> Option<PathBuf> {
    dirs::home_dir().map(|home| home.join(".gemini").join("antigravity-cli").join("brain"))
}

/// Eventos de um transcript inteiro. `projeto` vem do `history.jsonl` (ver
/// `projetos_das_conversas`); `id` identifica a conversa.
pub(crate) fn ler(text: &str, id: &str, projeto: &str) -> Leitura {
    let mut leitura = Leitura::default();
    let mut inicio: Option<i64> = None;
    let evento = |ts: i64, tipo: Tipo| Evento {
        ts,
        projeto: projeto.to_string(),
        tipo,
    };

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
        let Some(ts) = o
            .get("created_at")
            .and_then(Value::as_str)
            .and_then(ms_de_iso)
        else {
            continue;
        };

        if kind == "USER_INPUT" {
            let source = o.get("source").and_then(Value::as_str).unwrap_or("");
            if source == "USER_EXPLICIT" || source.is_empty() {
                inicio = Some(inicio.map_or(ts, |i| i.min(ts)));
                leitura
                    .eventos
                    .push(evento(ts, Tipo::Mensagem { usuario: true }));
            }
            continue;
        }

        inicio = Some(inicio.map_or(ts, |i| i.min(ts)));
        leitura
            .eventos
            .push(evento(ts, Tipo::Mensagem { usuario: false }));
        if let Some(calls) = o.get("tool_calls").and_then(Value::as_array) {
            for call in calls {
                let nome = call.get("name").and_then(Value::as_str).unwrap_or("");
                leitura
                    .eventos
                    .push(evento(ts, Tipo::Ferramenta(nome.to_string())));
            }
        }

        let n = |k: &str| o.get(k).and_then(Value::as_u64).unwrap_or(0);
        let t = Tokens4 {
            entrada: n("input_tokens"),
            saida: n("output_tokens"),
            cache_leitura: n("cache_read_tokens"),
            cache_escrita: 0,
        };
        if t.total() > 0 {
            let modelo = o
                .get("model")
                .and_then(Value::as_str)
                .filter(|m| !m.is_empty())
                .unwrap_or("gemini")
                .to_string();
            leitura.eventos.push(evento(ts, Tipo::Tokens { modelo, t }));
        }
    }

    if let Some(ts) = inicio {
        leitura.sessoes.push(Sessao {
            id: id.to_string(),
            ts,
            projeto: projeto.to_string(),
        });
    }
    leitura
}

/// Id da conversa de um transcript: a pasta `<id>` em
/// `brain/<id>/.system_generated/logs/transcript.jsonl`.
pub(crate) fn conversa_do_transcript(path: &Path) -> Option<String> {
    Some(
        path.parent()?
            .parent()?
            .parent()?
            .file_name()?
            .to_string_lossy()
            .to_string(),
    )
}

/// Projeto (nome da pasta do `workspace`) de cada conversa, lido do
/// `history.jsonl` ao lado da pasta `brain`.
pub(crate) fn projetos_das_conversas(brain: &Path) -> HashMap<String, String> {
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

/// Transcripts das conversas (`brain/<id>/.system_generated/logs/transcript.jsonl`).
pub(crate) fn arquivos(root: &Path) -> Vec<PathBuf> {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn le_mensagens_tokens_e_ferramentas() {
        let sample = concat!(
            r#"{"source":"USER_EXPLICIT","type":"USER_INPUT","created_at":"2026-12-04T13:51:00Z","content":"oi"}"#,
            "\n",
            r#"{"source":"MODEL","type":"PLANNER_RESPONSE","created_at":"2026-12-04T13:51:05Z","model":"gemini-4-neon-medium","input_tokens":1000,"cache_read_tokens":500,"output_tokens":200,"tool_calls":[{"name":"read_file"},{"name":"run_command"}]}"#,
            "\n",
            r#"{"source":"MODEL","type":"GENERIC","created_at":"2026-12-04T13:51:06Z","content":"ignored"}"#,
            "\n"
        );
        let l = ler(sample, "conv-1", "api");
        assert_eq!(l.sessoes.len(), 1);
        assert_eq!(l.sessoes[0].ts, ms_de_iso("2026-12-04T13:51:00Z").unwrap());
        let msgs = l
            .eventos
            .iter()
            .filter(|e| matches!(e.tipo, Tipo::Mensagem { .. }))
            .count();
        let tools = l
            .eventos
            .iter()
            .filter(|e| matches!(e.tipo, Tipo::Ferramenta(_)))
            .count();
        assert_eq!((msgs, tools), (2, 2));
        let tokens = l
            .eventos
            .iter()
            .find_map(|e| match &e.tipo {
                Tipo::Tokens { modelo, t } => Some((modelo.clone(), *t)),
                _ => None,
            })
            .unwrap();
        assert_eq!(tokens.0, "gemini-4-neon-medium");
        assert_eq!(
            (tokens.1.entrada, tokens.1.cache_leitura, tokens.1.saida),
            (1000, 500, 200)
        );
        assert!(l.eventos.iter().all(|e| e.projeto == "api"));
    }

    #[test]
    fn acha_transcripts_em_subpastas() {
        let dir = std::env::temp_dir().join(format!("ai-usage-gemini-dash-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let log_dir = dir.join("conv-1").join(".system_generated").join("logs");
        fs::create_dir_all(&log_dir).unwrap();
        fs::write(log_dir.join("transcript.jsonl"), "{}").unwrap();
        let files = arquivos(&dir);
        assert_eq!(files.len(), 1);
        assert_eq!(conversa_do_transcript(&files[0]).as_deref(), Some("conv-1"));
        let _ = fs::remove_dir_all(&dir);
    }
}
