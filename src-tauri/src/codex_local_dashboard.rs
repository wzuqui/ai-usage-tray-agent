// Leitor dos rollouts locais do Codex CLI para o Dashboard Codex, no mesmo
// formato de eventos do leitor do Claude (`usage_dashboard.rs`) e do Gemini
// (`gemini_dashboard.rs`). Os rollouts ficam em:
//   ~/.codex/sessions/AAAA/MM/DD/rollout-*.jsonl
//
// - Sessao: um arquivo (o `session_meta` traz o inicio, a pasta e a conta). Uma
//   sessao sem nenhuma atividade (aberta e fechada) nao conta.
// - Conta: `creator_account_id` do `session_meta` (o mesmo `account_id` do login).
// - Projeto: nome da pasta onde a sessao comecou (o `cwd` do `session_meta`).
// - Mensagens: eventos `item_completed` de `UserMessage` e `AgentMessage`.
// - Ferramentas: `function_call`, `custom_tool_call`, `local_shell_call` e
//   `web_search_call` dos `response_item`.
// - Tokens: os `token_count` trazem o total ACUMULADO da sessao; cada um conta a
//   diferenca para o anterior, no modelo do `turn_context` vigente. A entrada nao
//   inclui o cache (o `input_tokens` do Codex inclui, entao ele e' descontado).
//
// So' cobre o uso desta maquina, como os dashboards do Claude e do Gemini. Quem
// grava no banco e consulta por periodo e' `metricas.rs`.

use std::{
    fs,
    path::{Path, PathBuf},
};

use serde_json::Value;

use crate::metricas::{ms_de_iso, Evento, Leitura, Sessao, Tipo, Tokens4};

/// Pasta dos rollouts (`~/.codex/sessions`).
pub(crate) fn pasta() -> Option<PathBuf> {
    dirs::home_dir().map(|home| home.join(".codex").join("sessions"))
}

/// Rollouts (`*.jsonl`) da pasta, em qualquer subpasta de data.
pub(crate) fn arquivos(raiz: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    list_jsonl_files(raiz, &mut files);
    files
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

/// Eventos de um rollout inteiro. `id` identifica a sessao (o caminho do arquivo).
pub(crate) fn ler(text: &str, id: &str) -> Leitura {
    let mut leitura = Leitura::default();
    let mut proj: Option<String> = None;
    let mut modelo: Option<String> = None;
    let mut inicio: Option<i64> = None;
    // Ultimo total acumulado (entrada sem cache, saida, cache lido, cache gravado).
    let mut anterior = Tokens4::default();

    for line in text.lines() {
        if line.is_empty() {
            continue;
        }
        let Ok(o) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(ts) = o
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(ms_de_iso)
        else {
            continue;
        };
        if inicio.is_none() {
            inicio = Some(ts);
        }
        let Some(payload) = o.get("payload") else {
            continue;
        };
        let projeto = proj.clone().unwrap_or_default();
        let evento = |tipo: Tipo| Evento {
            ts,
            projeto: projeto.clone(),
            tipo,
        };
        match o.get("type").and_then(Value::as_str).unwrap_or("") {
            "session_meta" => {
                if let Some(t) = payload
                    .get("timestamp")
                    .and_then(Value::as_str)
                    .and_then(ms_de_iso)
                {
                    inicio = Some(t);
                }
                if proj.is_none() {
                    proj = payload
                        .get("cwd")
                        .and_then(Value::as_str)
                        .and_then(crate::tokens_projeto::nome_da_pasta);
                }
                if let Some(conta) = payload.get("creator_account_id").and_then(Value::as_str) {
                    leitura.dono = Some(conta.to_string());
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
                if let Some(nome) = ferramenta(payload) {
                    leitura.eventos.push(evento(Tipo::Ferramenta(nome)));
                }
            }
            "event_msg" => match payload.get("type").and_then(Value::as_str).unwrap_or("") {
                "item_completed" => {
                    let tipo = payload
                        .get("item")
                        .and_then(|i| i.get("type"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if tipo == "UserMessage" || tipo == "AgentMessage" {
                        leitura.eventos.push(evento(Tipo::Mensagem {
                            usuario: tipo == "UserMessage",
                        }));
                    }
                }
                "token_count" => {
                    let Some(uso) = payload.get("info").and_then(|i| i.get("total_token_usage"))
                    else {
                        continue;
                    };
                    let cache_leitura = num(uso, "cached_input_tokens");
                    let cache_escrita = num(uso, "cache_write_input_tokens");
                    let total = Tokens4 {
                        entrada: num(uso, "input_tokens")
                            .saturating_sub(cache_leitura + cache_escrita),
                        saida: num(uso, "output_tokens"),
                        cache_leitura,
                        cache_escrita,
                    };
                    // Total menor que o anterior: o acumulado recomecou.
                    let base = if total.entrada + total.saida < anterior.entrada + anterior.saida {
                        Tokens4::default()
                    } else {
                        anterior
                    };
                    anterior = total;
                    let delta = total.menos(&base);
                    if delta.total() == 0 {
                        continue;
                    }
                    leitura.eventos.push(evento(Tipo::Tokens {
                        modelo: modelo.clone().unwrap_or_else(|| "codex".to_string()),
                        t: delta,
                    }));
                }
                _ => {}
            },
            _ => {}
        }
    }
    if let (Some(ts), false) = (inicio, leitura.eventos.is_empty()) {
        leitura.sessoes.push(Sessao {
            id: id.to_string(),
            ts,
            projeto: proj.unwrap_or_default(),
        });
    }
    leitura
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn linha(v: Value) -> String {
        v.to_string()
    }

    pub(crate) fn rollout(conta: &str, cwd: &str) -> String {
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
    fn le_tokens_ferramentas_projeto_e_conta() {
        let l = ler(&rollout("acc-1", "/home/eu/api"), "r1");
        assert_eq!(l.dono.as_deref(), Some("acc-1"));
        assert_eq!(l.sessoes.len(), 1);
        assert_eq!(l.sessoes[0].projeto, "api");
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
        let mut soma = Tokens4::default();
        for e in &l.eventos {
            if let Tipo::Tokens { modelo, t } = &e.tipo {
                assert_eq!(modelo, "gpt-6.2-sol");
                soma.somar(t);
            }
        }
        assert_eq!(
            (soma.entrada, soma.saida, soma.cache_leitura),
            (600, 80, 900)
        );
        assert!(l.eventos.iter().all(|e| e.projeto == "api"));
    }

    #[test]
    fn sessao_sem_atividade_nao_conta() {
        let so_meta = linha(
            json!({"timestamp":"2026-12-05T10:00:00Z","type":"session_meta","payload":{
            "timestamp":"2026-12-05T10:00:00Z","cwd":"/p","creator_account_id":"a"}}),
        );
        assert!(ler(&so_meta, "r").sessoes.is_empty());
    }
}
