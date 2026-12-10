// Leitor dos transcripts locais do Claude Code para o Dashboard Claude. Replica o
// painel do Claude Desktop lendo as mesmas fontes:
//   1. ~/.claude/projects/**/*.jsonl  — transcripts vivos (~últimos 30 dias; o cleanup apaga os antigos)
//   2. ~/.claude/stats-cache.json     — resumo histórico consolidado antes do cleanup
// O mesmo para cada perfil lado a lado (`~/.claude-<nome>`, usado com
// `CLAUDE_CONFIG_DIR`): cada pasta tem os transcripts e o resumo dela.
//
// Este módulo só LÊ: transforma um transcript em eventos com horário (mensagem,
// ferramenta, tokens, sessão) e o `stats-cache.json` em totais por dia. Quem grava
// no banco e consulta por período é `metricas.rs`.
//
// Conta: cada transcript diz a conta da sessão nas linhas `session-owner`
// (`organizationUuid`); subagentes herdam a da sessão (resolvido em `metricas`).
// O resumo não diz a conta.
//
// Projeto = nome da pasta onde a sessão começou (o primeiro `cwd` do arquivo), a
// mesma regra do envio de tokens por projeto ao Loki.
// Para bater com o Desktop, a contagem NÃO deduplica linhas repetidas de message.id
// (sessões retomadas copiam linhas pro novo arquivo) — é assim que o app oficial conta.

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
};

use serde_json::Value;

use crate::metricas::{ms_de_iso, Evento, Leitura, ResumoDia, Sessao, Tipo, Tokens4};

/// Pastas de configuração do Claude Code (a padrão e os perfis), cada uma com os
/// seus `projects/` e `stats-cache.json`.
pub(crate) fn pastas() -> Vec<PathBuf> {
    crate::tokens_projeto::pastas_claude(dirs::home_dir().as_deref())
        .into_iter()
        .filter_map(|projects| projects.parent().map(Path::to_path_buf))
        .collect()
}

/// Transcripts (`*.jsonl`, subagentes inclusive) de uma pasta de configuração.
pub(crate) fn arquivos(pasta: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    list_jsonl_files(&pasta.join("projects"), &mut files);
    files
}

/// Eventos de um transcript inteiro, na ordem das linhas.
pub(crate) fn ler(text: &str) -> Leitura {
    let mut leitura = Leitura::default();
    let mut first_ts_by_session: HashMap<String, i64> = HashMap::new();
    // Projeto da sessão: o primeiro `cwd` do arquivo.
    let mut proj: Option<String> = None;

    for line in text.lines() {
        if line.is_empty() {
            continue;
        }
        let Ok(o) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let kind = o.get("type").and_then(Value::as_str).unwrap_or("");
        if kind == "session-owner" {
            if let Some(org) = o.get("organizationUuid").and_then(Value::as_str) {
                leitura.dono = Some(org.to_string());
            }
            continue;
        }
        if kind != "user" && kind != "assistant" {
            continue;
        }
        if proj.is_none() {
            proj = o
                .get("cwd")
                .and_then(Value::as_str)
                .and_then(crate::tokens_projeto::nome_da_pasta);
        }
        let Some(ts) = o
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(ms_de_iso)
        else {
            continue;
        };
        let projeto = proj.clone().unwrap_or_default();
        let evento = |tipo: Tipo| Evento {
            ts,
            projeto: projeto.clone(),
            tipo,
        };

        if let Some(session_id) = o.get("sessionId").and_then(Value::as_str) {
            let is_sidechain = o
                .get("isSidechain")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !is_sidechain {
                first_ts_by_session
                    .entry(session_id.to_string())
                    .and_modify(|atual| *atual = (*atual).min(ts))
                    .or_insert(ts);
            }
        }

        let message = o.get("message");
        let content = message
            .and_then(|m| m.get("content"))
            .and_then(Value::as_array);

        if kind == "user" {
            if o.get("isMeta").and_then(Value::as_bool).unwrap_or(false) {
                continue;
            }
            // respostas de tool chegam como "user" com content [{type:'tool_result'}] — não são mensagens humanas
            let is_tool_result = content.is_some_and(|items| {
                items
                    .iter()
                    .any(|c| c.get("type").and_then(Value::as_str) == Some("tool_result"))
            });
            if !is_tool_result {
                leitura
                    .eventos
                    .push(evento(Tipo::Mensagem { usuario: true }));
            }
            continue;
        }

        leitura
            .eventos
            .push(evento(Tipo::Mensagem { usuario: false }));
        if let Some(items) = content {
            for c in items {
                if c.get("type").and_then(Value::as_str) == Some("tool_use") {
                    let nome = c.get("name").and_then(Value::as_str).unwrap_or("");
                    leitura
                        .eventos
                        .push(evento(Tipo::Ferramenta(nome.to_string())));
                }
            }
        }

        let usage = message.and_then(|m| m.get("usage"));
        let model = message.and_then(|m| m.get("model")).and_then(Value::as_str);
        if let (Some(usage), Some(model)) = (usage, model) {
            if !model.starts_with('<') {
                let read = |key: &str| usage.get(key).and_then(Value::as_u64).unwrap_or(0);
                leitura.eventos.push(evento(Tipo::Tokens {
                    modelo: model.to_string(),
                    t: Tokens4 {
                        entrada: read("input_tokens"),
                        saida: read("output_tokens"),
                        cache_leitura: read("cache_read_input_tokens"),
                        cache_escrita: read("cache_creation_input_tokens"),
                    },
                }));
            }
        }
    }

    let projeto = proj.unwrap_or_default();
    let mut sessoes: Vec<Sessao> = first_ts_by_session
        .into_iter()
        .map(|(id, ts)| Sessao {
            id,
            ts,
            projeto: projeto.clone(),
        })
        .collect();
    sessoes.sort_by_key(|s| s.ts);
    leitura.sessoes = sessoes;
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

/// Resumo do `stats-cache.json`: cobre o período cujos transcripts já foram
/// apagados pelo cleanup. Totais por dia ("AAAA-MM-DD", fuso local), sem conta nem
/// projeto. `None` sem o arquivo (ou ilegível).
pub(crate) fn resumo(pasta: &Path) -> Option<Vec<ResumoDia>> {
    let raw = fs::read_to_string(pasta.join("stats-cache.json")).ok()?;
    let cache: Value = serde_json::from_str(&raw).ok()?;
    let last_computed_date = cache.get("lastComputedDate")?.as_str()?.to_string();

    let mut days: HashMap<String, ResumoDia> = HashMap::new();
    let dia = |days: &mut HashMap<String, ResumoDia>, date: &str| -> Option<()> {
        if date > last_computed_date.as_str() {
            return None;
        }
        days.entry(date.to_string()).or_insert_with(|| ResumoDia {
            data: date.to_string(),
            ..ResumoDia::default()
        });
        Some(())
    };

    if let Some(activity) = cache.get("dailyActivity").and_then(Value::as_array) {
        for entry in activity {
            let Some(date) = entry.get("date").and_then(Value::as_str) else {
                continue;
            };
            if dia(&mut days, date).is_none() {
                continue;
            }
            let d = days.get_mut(date)?;
            let n = |k: &str| entry.get(k).and_then(Value::as_u64).unwrap_or(0);
            d.mensagens = n("messageCount");
            d.ferramentas = n("toolCallCount");
            d.sessoes = n("sessionCount");
        }
    }

    // dailyModelTokens traz só o TOTAL por modelo/dia, e esse total inclui o cache
    // (lido e criado), que costuma ser a maior parte. A divisão nos quatro tipos
    // vem da proporção global de cada modelo em modelUsage (a soma por modelo
    // fecha com o painel). Antes só se dividia entre entrada e saída, e o cache
    // inteiro acabava contado como saída.
    let mut proporcao: HashMap<String, [f64; 4]> = HashMap::new();
    if let Some(model_usage) = cache.get("modelUsage").and_then(Value::as_object) {
        for (model, usage) in model_usage {
            let f = |k: &str| usage.get(k).and_then(Value::as_f64).unwrap_or(0.0);
            let partes = [
                f("inputTokens"),
                f("outputTokens"),
                f("cacheReadInputTokens"),
                f("cacheCreationInputTokens"),
            ];
            let total: f64 = partes.iter().sum();
            if total > 0.0 {
                proporcao.insert(model.clone(), partes.map(|p| p / total));
            }
        }
    }

    if let Some(daily_tokens) = cache.get("dailyModelTokens").and_then(Value::as_array) {
        for entry in daily_tokens {
            let Some(date) = entry.get("date").and_then(Value::as_str) else {
                continue;
            };
            let Some(by_model) = entry.get("tokensByModel").and_then(Value::as_object) else {
                continue;
            };
            if dia(&mut days, date).is_none() {
                continue;
            }
            let d = days.get_mut(date)?;
            for (model, total) in by_model {
                let total = total.as_f64().unwrap_or(0.0);
                // Sem proporção conhecida: tudo como entrada (melhor que inventar).
                let p = proporcao
                    .get(model)
                    .copied()
                    .unwrap_or([1.0, 0.0, 0.0, 0.0]);
                let parte = |i: usize| (total * p[i]).round().max(0.0) as u64;
                d.modelos.push((
                    model.clone(),
                    Tokens4 {
                        entrada: parte(0),
                        saida: parte(1),
                        cache_leitura: parte(2),
                        cache_escrita: parte(3),
                    },
                ));
            }
        }
    }

    let mut dias: Vec<ResumoDia> = days.into_values().collect();
    dias.sort_by(|a, b| a.data.cmp(&b.data));
    Some(dias)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn le_mensagens_ferramentas_tokens_sessao_e_dono() {
        let texto = concat!(
            r#"{"type":"session-owner","organizationUuid":"org-1"}"#,
            "\n",
            r#"{"type":"user","cwd":"/p/api","sessionId":"s1","timestamp":"2026-12-05T10:00:00Z","message":{"content":[{"type":"text","text":"oi"}]}}"#,
            "\n",
            r#"{"type":"assistant","cwd":"/p/api","sessionId":"s1","timestamp":"2026-12-05T10:00:05Z","message":{"model":"claude-opus-4-8","usage":{"input_tokens":10,"output_tokens":20,"cache_read_input_tokens":30,"cache_creation_input_tokens":40},"content":[{"type":"tool_use","name":"Bash"}]}}"#,
            "\n",
            r#"{"type":"user","cwd":"/p/api","sessionId":"s1","timestamp":"2026-12-05T10:00:06Z","message":{"content":[{"type":"tool_result"}]}}"#,
            "\n"
        );
        let l = ler(texto);
        assert_eq!(l.dono.as_deref(), Some("org-1"));
        assert_eq!(l.sessoes.len(), 1);
        assert_eq!(l.sessoes[0].projeto, "api");
        let tipos: Vec<&Tipo> = l.eventos.iter().map(|e| &e.tipo).collect();
        assert_eq!(tipos.len(), 4, "{tipos:?}");
        assert!(matches!(tipos[0], Tipo::Mensagem { usuario: true }));
        assert!(matches!(tipos[1], Tipo::Mensagem { usuario: false }));
        assert!(matches!(tipos[2], Tipo::Ferramenta(n) if n == "Bash"));
        assert!(
            matches!(tipos[3], Tipo::Tokens { t, .. } if t.entrada == 10 && t.cache_escrita == 40)
        );
    }
}
