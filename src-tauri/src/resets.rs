// Resets bonus (banked / promocionais) por provedor e notificacoes nativas.
//
// Cada provedor que oferece creditos de reset com validade (hoje o Codex, via
// `chatgpt.com/backend-api/wham/rate-limit-reset-credits`; arquitetura pronta
// para plugar Claude ou outros quando houver endpoint confirmado) popula o
// cache em memoria (`EstadoResets`). Provedores sem suporte (ex.: Gemini) nao
// entram na lista.
//
// As preferencias e o historico de deduplicacao de alertas vivem em
// `contas.json` (nunca em `config.json`, preservando compatibilidade com
// versoes anteriores).

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use chrono::{DateTime, Local, Utc};
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tauri::{AppHandle, Runtime};
#[cfg(not(target_os = "linux"))]
use tauri_plugin_notification::NotificationExt;

use crate::contas::{self, NotificacoesResetsConfig, Provedor, ResetsNotifEstado};
use crate::{
    append_log_line, resolve_codex_auth_file, Alvo, OpenCodeAuth, RuntimePaths, SharedState,
};

/// Cadencia de revalidacao periodica dos resets quando a contagem em
/// `wham/usage` nao mudou. Se a contagem mudar (novo reset recebido ou reset
/// consumido), a coleta acontece imediatamente no ciclo atual.
const REVALIDAR_CADENCIA: Duration = Duration::from_secs(5 * 60);

/// Espera minima apos uma falha HTTP antes de tentar consultar resets novamente
/// (evita spam de logs/requisicoes a cada 10s se o endpoint estiver indisponivel,
/// sem demorar 5 min para se recuperar de uma falha pontual).
const BACKOFF_FALHA: Duration = Duration::from_secs(60);

/// Limite maximo de marcos de deduplicacao mantidos em `contas.json`.
const MAX_ENVIADOS_HISTORICO: usize = 200;

/// Um credito de reset bonus ativo (disponivel e ainda nao expirado).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResetBonus {
    pub id: String,
    pub provedor: String,
    pub chave_conta: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rotulo_conta: Option<String>,
    pub titulo: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub descricao: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tipo: Option<String>,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub concedido_em: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expira_em: Option<String>,
}

/// Resumo leve por conta, embutido nos cards da tela "Uso atual".
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResumoContaResets {
    pub quantidade: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proximo_expira_em: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct CacheContaResets {
    resets: Vec<ResetBonus>,
    ultimo_count_conhecido: Option<u64>,
    ultima_coleta_em: Option<Instant>,
    ultima_falha_em: Option<Instant>,
    atualizado_em: Option<String>,
    /// `true` apos pelo menos uma leitura HTTP bem-sucedida desta conta.
    coletado_com_sucesso: bool,
}

/// Estado em memoria compartilhado no `SharedState`.
#[derive(Debug, Default)]
pub struct EstadoResets {
    por_conta: Mutex<BTreeMap<String, CacheContaResets>>,
}

impl EstadoResets {
    pub fn reter_contas(&self, chaves_ativas: &[String]) {
        let mut guard = self
            .por_conta
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.retain(|chave, _| chaves_ativas.iter().any(|ativa| ativa == chave));
    }

    pub fn remover_conta(&self, chave: &str) {
        let mut guard = self
            .por_conta
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.remove(chave);
    }

    pub fn remover_provedor(&self, provedor: Provedor) {
        let prefixo = format!("{}:", provedor.chave());
        let mut guard = self
            .por_conta
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.retain(|chave, _| !chave.starts_with(&prefixo) && chave != provedor.chave());
    }

    pub fn resumo_por_conta(
        &self,
        chaves_permitidas: &[String],
        agora: DateTime<Utc>,
    ) -> BTreeMap<String, ResumoContaResets> {
        let guard = self
            .por_conta
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut out = BTreeMap::new();
        for (chave, cache) in guard.iter() {
            if !chaves_permitidas.iter().any(|c| c == chave) {
                continue;
            }
            let ativos: Vec<&ResetBonus> = cache
                .resets
                .iter()
                .filter(|r| reset_ainda_valido(r, agora))
                .collect();
            if ativos.is_empty() {
                continue;
            }
            let proximo = ativos
                .iter()
                .filter_map(|r| {
                    r.expira_em
                        .as_deref()
                        .and_then(|s| parse_rfc3339(s).map(|dt| (dt, s.to_string())))
                })
                .min_by_key(|(dt, _)| *dt)
                .map(|(_, iso)| iso);
            out.insert(
                chave.clone(),
                ResumoContaResets {
                    quantidade: ativos.len(),
                    proximo_expira_em: proximo,
                },
            );
        }
        out
    }

    /// Snapshot de todos os resets ativos para a tela "Resets" (somente leitura).
    /// Filtra apenas as contas presentes em `rotulos` (habilitadas e conectadas).
    pub fn snapshot_para_ui(
        &self,
        rotulos: &BTreeMap<String, Option<String>>,
        dias_aviso: u32,
        agora: DateTime<Utc>,
    ) -> Value {
        let guard = self
            .por_conta
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut lista: Vec<ResetBonus> = Vec::new();
        let mut ultimo_ts: Option<(DateTime<Utc>, String)> = None;

        for (chave, cache) in guard.iter() {
            let Some(rotulo_opt) = rotulos.get(chave) else {
                continue;
            };
            if let Some(ts) = &cache.atualizado_em {
                if let Some(dt) = parse_rfc3339(ts) {
                    if ultimo_ts.as_ref().map(|(cur, _)| dt > *cur).unwrap_or(true) {
                        ultimo_ts = Some((dt, ts.clone()));
                    }
                }
            }
            for r in &cache.resets {
                if !reset_ainda_valido(r, agora) {
                    continue;
                }
                let mut item = r.clone();
                item.rotulo_conta = rotulo_opt.clone().or(item.rotulo_conta);
                lista.push(item);
            }
        }

        // Ordena pelo vencimento mais proximo primeiro; sem data vai para o fim.
        lista.sort_by(|a, b| {
            let da = a.expira_em.as_deref().and_then(parse_rfc3339);
            let db = b.expira_em.as_deref().and_then(parse_rfc3339);
            match (da, db) {
                (Some(x), Some(y)) => x.cmp(&y),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => a.id.cmp(&b.id),
            }
        });

        json!({
            "atualizadoEm": ultimo_ts.map(|(_, iso)| iso),
            "diasAviso": dias_aviso,
            "totalDisponiveis": lista.len(),
            "resets": lista,
        })
    }
}

fn parse_rfc3339(raw: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw.trim())
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

fn reset_ainda_valido(reset: &ResetBonus, agora: DateTime<Utc>) -> bool {
    if !reset.status.eq_ignore_ascii_case("available") {
        return false;
    }
    match reset.expira_em.as_deref().and_then(parse_rfc3339) {
        Some(exp) => exp > agora,
        None => true,
    }
}

// ---- Coleta Codex (`chatgpt.com/backend-api/wham/rate-limit-reset-credits`) -

#[derive(Debug, Deserialize)]
struct CodexResetCreditsResponse {
    #[serde(default)]
    credits: Option<Vec<CodexResetCreditItem>>,
    available_count: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct CodexResetCreditItem {
    id: Option<String>,
    reset_type: Option<String>,
    status: Option<String>,
    granted_at: Option<String>,
    expires_at: Option<String>,
    redeemed_at: Option<String>,
    title: Option<String>,
    description: Option<String>,
}

/// Interpreta o JSON de `wham/rate-limit-reset-credits`, mantendo apenas
/// creditos disponiveis (nao resgatados e ainda dentro da validade).
pub(crate) fn parse_codex_resets_json(
    raw: &str,
    chave_conta: &str,
    rotulo_conta: Option<String>,
    agora: DateTime<Utc>,
) -> Result<(Vec<ResetBonus>, Option<u64>), String> {
    let payload: CodexResetCreditsResponse = serde_json::from_str(raw)
        .map_err(|error| format!("Falha ao decodificar resets do Codex: {error}"))?;

    let mut ativos = Vec::new();
    for item in payload.credits.unwrap_or_default() {
        let Some(id) = item
            .id
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let status = item.status.unwrap_or_default().trim().to_ascii_lowercase();
        let ja_resgatado = item
            .redeemed_at
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
        if status != "available" || ja_resgatado {
            continue;
        }
        let expira_em = match item
            .expires_at
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        {
            Some(raw_exp) => {
                let Some(exp) = parse_rfc3339(&raw_exp) else {
                    continue;
                };
                if exp <= agora {
                    continue;
                }
                Some(raw_exp)
            }
            None => None,
        };
        let titulo = item
            .title
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Reset gratuito do Codex".to_string());
        let descricao = item
            .description
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let concedido_em = item
            .granted_at
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        ativos.push(ResetBonus {
            id,
            provedor: Provedor::Codex.chave().to_string(),
            chave_conta: chave_conta.to_string(),
            rotulo_conta: rotulo_conta.clone(),
            titulo,
            descricao,
            tipo: item.reset_type,
            status,
            concedido_em,
            expira_em,
        });
    }

    Ok((ativos, payload.available_count))
}

fn coletar_codex_resets(
    client: &Client,
    arquivo: &Path,
    chave_conta: &str,
    rotulo_conta: Option<String>,
) -> Result<(Vec<ResetBonus>, Option<u64>), String> {
    let auth_path = resolve_codex_auth_file(client, arquivo)?;
    let auth_raw = fs::read_to_string(&auth_path)
        .map_err(|error| format!("Falha ao ler auth.json do Codex: {error}"))?;
    let auth: OpenCodeAuth =
        serde_json::from_str(&auth_raw).map_err(|error| format!("auth.json invalido: {error}"))?;
    let openai_access = auth.openai.and_then(|value| value.access);
    let (tokens_access, account_id) = auth
        .tokens
        .map_or((None, None), |value| (value.access_token, value.account_id));
    let token = openai_access
        .or(tokens_access)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "Token ausente no auth.json do Codex.".to_string())?;
    let account_id = account_id
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());

    let mut request = client
        .get("https://chatgpt.com/backend-api/wham/rate-limit-reset-credits")
        .header("accept", "application/json")
        .header("accept-language", "pt-BR,pt;q=0.9,en;q=0.8")
        .header("authorization", format!("Bearer {token}"))
        .header("cache-control", "no-cache")
        .header("pragma", "no-cache")
        .header("oai-language", "pt-BR");
    if let Some(account_id) = account_id {
        request = request.header("chatgpt-account-id", account_id);
    }

    let response = request
        .send()
        .map_err(|error| format!("Falha HTTP ao consultar resets do Codex: {error}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "Codex resets retornou status HTTP {}.",
            response.status()
        ));
    }
    let body = response
        .text()
        .map_err(|error| format!("Falha ao ler resposta de resets do Codex: {error}"))?;
    parse_codex_resets_json(&body, chave_conta, rotulo_conta, Utc::now())
}

/// Decide se vale consultar o endpoint detalhado de resets do Codex neste ciclo.
fn precisa_revalidar(cache: Option<&CacheContaResets>, hint_count: Option<u64>) -> bool {
    let Some(cache) = cache else {
        return true;
    };
    // Em caso de falha recente, aguarda o backoff antes de tentar novamente
    // (evita spam de logs/GETs em todo ciclo de 10s).
    if let Some(falha_em) = cache.ultima_falha_em {
        if falha_em.elapsed() < BACKOFF_FALHA {
            return false;
        }
    }
    if !cache.coletado_com_sucesso {
        return true;
    }
    if let Some(hint) = hint_count {
        if cache.ultimo_count_conhecido != Some(hint) {
            return true;
        }
        // Contagem continua zero, cache ja' esta' vazio e ja' coletamos com sucesso: evita GET ocioso.
        if hint == 0 && cache.resets.is_empty() {
            return false;
        }
    }
    match cache.ultima_coleta_em {
        Some(ts) => ts.elapsed() >= REVALIDAR_CADENCIA,
        None => true,
    }
}

/// Sincroniza os resets bonus de todas as contas suportadas (em paralelo) e
/// avalia notificacoes pendentes. Chamado ao final de cada ciclo de coleta.
pub(crate) fn sincronizar_e_notificar<R: Runtime>(
    app: &AppHandle<R>,
    paths: &RuntimePaths,
    shared: &SharedState,
    client: &Client,
    alvos: &[Alvo],
    hints_codex: &BTreeMap<String, Option<u64>>,
) {
    let chaves_ativas: Vec<String> = alvos
        .iter()
        .filter(|a| a.chave.contains(':'))
        .map(|a| a.chave.clone())
        .collect();
    shared.resets.reter_contas(&chaves_ativas);

    // Seleciona quais contas Codex realmente precisam de consulta HTTP neste ciclo.
    let mut pendentes: Vec<(&Alvo, Option<u64>)> = Vec::new();
    let agora_iso = Utc::now().to_rfc3339();
    for alvo in alvos {
        if alvo.provedor != Provedor::Codex {
            continue;
        }
        // So' consulta contas reais cuja coleta principal de uso teve sucesso neste ciclo
        // (evita spam de logs/erros quando desconectado ou offline).
        let Some(&hint) = hints_codex.get(&alvo.chave) else {
            continue;
        };
        let precisa = {
            let guard = shared
                .resets
                .por_conta
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            precisa_revalidar(guard.get(&alvo.chave), hint)
        };
        if !precisa {
            let mut guard = shared
                .resets
                .por_conta
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(cache) = guard.get_mut(&alvo.chave) {
                if cache.coletado_com_sucesso && cache.ultima_falha_em.is_none() {
                    cache.atualizado_em = Some(agora_iso.clone());
                }
            }
            continue;
        }
        pendentes.push((alvo, hint));
    }

    if !pendentes.is_empty() {
        let prefs_snapshot = contas::ler_prefs(&paths.config_dir);
        let resultados: Vec<Result<(Vec<ResetBonus>, Option<u64>), String>> =
            thread::scope(|scope| {
                let handles: Vec<_> = pendentes
                    .iter()
                    .map(|(alvo, _)| {
                        let rotulo = prefs_snapshot
                            .apelido(&alvo.chave)
                            .map(str::to_string)
                            .or_else(|| {
                                crate::codex_auth::identity(&alvo.arquivo)
                                    .and_then(|(_, email)| email)
                            });
                        scope.spawn(move || {
                            coletar_codex_resets(client, &alvo.arquivo, &alvo.chave, rotulo)
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| {
                        h.join()
                            .unwrap_or_else(|_| Err("Panico ao coletar resets do Codex.".into()))
                    })
                    .collect()
            });

        // Revalida quais contas continuam conectadas/habilitadas apos o I/O de rede
        // para nao re-inserir no cache uma conta removida durante o GET.
        let config_atual = crate::read_config(paths);
        let codex_ativo = config_atual.providers.codex.habilitado;
        let contas_atuais: Vec<String> = if codex_ativo {
            contas::listar(&paths.config_dir, Provedor::Codex)
                .into_iter()
                .map(|c| c.chave)
                .collect()
        } else {
            Vec::new()
        };

        let agora_pos = Utc::now().to_rfc3339();
        for ((alvo, hint), resultado) in pendentes.into_iter().zip(resultados) {
            if !contas_atuais.iter().any(|c| c == &alvo.chave) {
                shared.resets.remover_conta(&alvo.chave);
                continue;
            }
            match resultado {
                Ok((ativos, count)) => {
                    let mut guard = shared
                        .resets
                        .por_conta
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    // Guarda `hint` (de `wham/usage`) prioritariamente porque e' o
                    // valor comparado em `precisa_revalidar`.
                    let count_final = hint.or(count).or(Some(ativos.len() as u64));
                    guard.insert(
                        alvo.chave.clone(),
                        CacheContaResets {
                            resets: ativos,
                            ultimo_count_conhecido: count_final,
                            ultima_coleta_em: Some(Instant::now()),
                            ultima_falha_em: None,
                            atualizado_em: Some(agora_pos.clone()),
                            coletado_com_sucesso: true,
                        },
                    );
                }
                Err(error) => {
                    let mut guard = shared
                        .resets
                        .por_conta
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    let entry = guard.entry(alvo.chave.clone()).or_default();
                    entry.ultima_falha_em = Some(Instant::now());
                    // Se `wham/usage` ja' confirmou 0 resets disponiveis, limpa
                    // creditos antigos do cache para nao alertar sobre reset ja' usado.
                    if hint == Some(0) {
                        entry.resets.clear();
                        entry.ultimo_count_conhecido = Some(0);
                    }
                    drop(guard);
                    let _ = append_log_line(
                        paths,
                        "warn",
                        &error,
                        Some(json!({ "ferramenta": "codex" })),
                    );
                }
            }
        }
    }

    avaliar_e_disparar_notificacoes(app, paths, shared);
}

// ---- Motor de notificacoes (puro + despacho via tauri-plugin-notification) --

#[derive(Debug, Clone, PartialEq)]
struct NotificacaoPlanejada {
    titulo: String,
    corpo: String,
    som: bool,
    /// Marcos de deduplicacao que devem ser persistidos apos o envio bem-sucedido.
    marcos: Vec<String>,
}

fn nome_provedor(chave: &str) -> &'static str {
    match chave {
        "codex" => "Codex",
        "claude" => "Claude",
        "gemini" => "Gemini",
        _ => "Provedor",
    }
}

fn rotulo_curto(reset: &ResetBonus) -> String {
    let prov = nome_provedor(&reset.provedor);
    match reset
        .rotulo_conta
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(apelido) => format!("{prov} ({apelido})"),
        None => prov.to_string(),
    }
}

fn formatar_data_local(dt: DateTime<Utc>) -> String {
    dt.with_timezone(&Local)
        .format("%d/%m às %H:%M")
        .to_string()
}

fn marcar_enviado(estado: &mut ResetsNotifEstado, chave: String, ids_ativos: &[&str]) {
    if !estado.enviados.iter().any(|item| item == &chave) {
        estado.enviados.push(chave);
        if estado.enviados.len() > MAX_ENVIADOS_HISTORICO {
            // Remove primeiro entradas antigas cujos reset_ids nao estao mais ativos,
            // preservando marcos de creditos ainda validos na conta.
            let mut removidos = 0usize;
            let alvo_remover = estado.enviados.len() - MAX_ENVIADOS_HISTORICO;
            estado.enviados.retain(|item| {
                if removidos >= alvo_remover {
                    return true;
                }
                let id = item.split('|').nth(1).unwrap_or("");
                if ids_ativos.contains(&id) {
                    return true;
                }
                removidos += 1;
                false
            });
            if estado.enviados.len() > MAX_ENVIADOS_HISTORICO {
                let excesso = estado.enviados.len() - MAX_ENVIADOS_HISTORICO;
                estado.enviados.drain(0..excesso);
            }
        }
    }
}

fn ja_enviado(estado: &ResetsNotifEstado, chave: &str) -> bool {
    estado.enviados.iter().any(|item| item == chave)
}

/// Funcao pura que decide quais notificacoes disparar e semeia contas/resets
/// vistos. Os marcos dos alertas emitidos vao em `NotificacaoPlanejada::marcos`
/// para serem persistidos apenas apos o despacho bem-sucedido.
fn planejar_notificacoes(
    agora: DateTime<Utc>,
    cfg: &NotificacoesResetsConfig,
    estado: &mut ResetsNotifEstado,
    contas_coletadas: &[(String, Vec<ResetBonus>)],
) -> Vec<NotificacaoPlanejada> {
    let mut fila = Vec::new();
    let dias_aviso = cfg.dias_antes_vencer.clamp(1, 30) as i64;
    let ids_ativos: Vec<&str> = contas_coletadas
        .iter()
        .flat_map(|(_, lista)| lista.iter())
        .filter(|r| reset_ainda_valido(r, agora))
        .map(|r| r.id.as_str())
        .collect();

    for (chave_conta, resets) in contas_coletadas {
        let ativos: Vec<&ResetBonus> = resets
            .iter()
            .filter(|r| reset_ainda_valido(r, agora))
            .collect();

        // Primeiro scan desta conta: semeia os resets ja existentes como "vistos"
        // para nao disparar "novo reset recebido" no primeiro boot apos atualizar.
        let recem_inicializada = !estado.contas_inicializadas.iter().any(|c| c == chave_conta);
        if recem_inicializada {
            estado.contas_inicializadas.push(chave_conta.clone());
            for reset in &ativos {
                marcar_enviado(
                    estado,
                    format!("{chave_conta}|{}|recebido", reset.id),
                    &ids_ativos,
                );
            }
        }

        // Se o usuario desligou `habilitado` ou `ao_receber`, marca os resets
        // atuais como vistos para evitar enxurrada de "novo reset" ao reativar.
        if !cfg.habilitado {
            for reset in &ativos {
                marcar_enviado(
                    estado,
                    format!("{chave_conta}|{}|recebido", reset.id),
                    &ids_ativos,
                );
            }
            continue;
        }

        for reset in &ativos {
            let origem = rotulo_curto(reset);
            let chave_recebido = format!("{chave_conta}|{}|recebido", reset.id);

            // 1) Novo reset recebido (apenas apos o scan inicial da conta).
            if !recem_inicializada && !ja_enviado(estado, &chave_recebido) {
                if cfg.ao_receber {
                    let corpo = match reset.expira_em.as_deref().and_then(parse_rfc3339) {
                        Some(exp) => {
                            let dias = (exp - agora).num_days();
                            let data = formatar_data_local(exp);
                            if dias >= 1 {
                                format!("{} — válido por {dias}d (até {data}).", reset.titulo)
                            } else {
                                format!("{} — válido até {data}.", reset.titulo)
                            }
                        }
                        None => format!("{} disponível na conta.", reset.titulo),
                    };
                    fila.push(NotificacaoPlanejada {
                        titulo: format!("Novo reset no {origem}"),
                        corpo,
                        som: cfg.som,
                        marcos: vec![chave_recebido],
                    });
                } else {
                    marcar_enviado(estado, chave_recebido, &ids_ativos);
                }
            }

            // 2) Avisos de vencimento proximo (24h tem prioridade sobre N dias).
            let Some(exp) = reset.expira_em.as_deref().and_then(parse_rfc3339) else {
                continue;
            };
            let restante = exp - agora;
            if restante <= chrono::Duration::zero() {
                continue;
            }

            // Chave independente de `dias_aviso` para que alterar a antecedencia
            // nas Configuracoes nao repita um aviso ja' enviado para este reset.
            let chave_24h = format!("{chave_conta}|{}|aviso:24h", reset.id);
            let chave_dias = format!("{chave_conta}|{}|aviso:dias", reset.id);

            if cfg.lembrete_24h && restante <= chrono::Duration::hours(24) {
                if !ja_enviado(estado, &chave_24h) {
                    let prazo_curto = if restante.num_hours() >= 1 {
                        format!("{}h", restante.num_hours())
                    } else {
                        format!("{}min", restante.num_minutes().max(1))
                    };
                    fila.push(NotificacaoPlanejada {
                        titulo: format!("Reset do {origem} vence em {prazo_curto}"),
                        corpo: format!("{} expira em {}.", reset.titulo, formatar_data_local(exp)),
                        som: cfg.som,
                        // Evita disparar o aviso de N dias logo em seguida.
                        marcos: vec![chave_24h, chave_dias],
                    });
                }
            } else if cfg.antes_de_vencer
                && restante <= chrono::Duration::days(dias_aviso)
                && !ja_enviado(estado, &chave_dias)
            {
                let dias_restantes = ((restante.num_hours() + 23) / 24).max(1);
                let unidade = if dias_restantes == 1 { "dia" } else { "dias" };
                fila.push(NotificacaoPlanejada {
                    titulo: format!("Reset do {origem} vence em {dias_restantes} {unidade}"),
                    corpo: format!("{} expira em {}.", reset.titulo, formatar_data_local(exp)),
                    som: cfg.som,
                    marcos: vec![chave_dias],
                });
            }
        }
    }

    fila
}

fn avaliar_e_disparar_notificacoes<R: Runtime>(
    app: &AppHandle<R>,
    paths: &RuntimePaths,
    shared: &SharedState,
) {
    let mut contas_coletadas: Vec<(String, Vec<ResetBonus>)> = {
        let guard = shared
            .resets
            .por_conta
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .iter()
            .filter(|(_, cache)| cache.coletado_com_sucesso)
            .map(|(chave, cache)| (chave.clone(), cache.resets.clone()))
            .collect()
    };
    if contas_coletadas.is_empty() {
        return;
    }

    let agora = Utc::now();
    let planejadas =
        match contas::atualizar_resets_notif_estado(&paths.config_dir, |prefs, estado| {
            // Aplica apelido mais recente de `contas.json` antes de formatar notificacoes.
            for (chave, resets) in &mut contas_coletadas {
                if let Some(apelido) = prefs.apelido(chave) {
                    for reset in resets {
                        reset.rotulo_conta = Some(apelido.to_string());
                    }
                }
            }
            let cfg = prefs.notificacoes_resets();
            planejar_notificacoes(agora, &cfg, estado, &contas_coletadas)
        }) {
            Ok(lista) => lista,
            Err(error) => {
                let _ = append_log_line(
                    paths,
                    "warn",
                    &format!("Falha ao atualizar estado de notificações de resets: {error}"),
                    None,
                );
                return;
            }
        };

    // Dispara fora das travas e persiste apenas os marcos cujo envio deu certo.
    let mut marcos_confirmados: Vec<String> = Vec::new();
    for notif in planejadas {
        match enviar_notificacao(app, &notif.titulo, &notif.corpo, notif.som) {
            Ok(()) => marcos_confirmados.extend(notif.marcos),
            Err(error) => {
                let _ = append_log_line(
                    paths,
                    "warn",
                    &format!("Falha ao exibir notificação nativa: {error}"),
                    None,
                );
            }
        }
    }

    if !marcos_confirmados.is_empty() {
        let ids_ativos: Vec<&str> = contas_coletadas
            .iter()
            .flat_map(|(_, lista)| lista.iter())
            .filter(|r| reset_ainda_valido(r, agora))
            .map(|r| r.id.as_str())
            .collect();
        if let Err(error) = contas::atualizar_resets_notif_estado(&paths.config_dir, |_, estado| {
            for marco in marcos_confirmados {
                marcar_enviado(estado, marco, &ids_ativos);
            }
        }) {
            let _ = append_log_line(
                paths,
                "warn",
                &format!("Falha ao salvar deduplicação de notificações: {error}"),
                None,
            );
        }
    }
}

/// Dispara uma notificacao nativa do SO.
/// - No Linux, usa `notify-rust` diretamente para enviar `SuppressSound(true)`
///   quando `som == false` e propagar erros reais do daemon D-Bus.
/// - No Windows (e macOS), usa `tauri-plugin-notification` para manter o
///   suporte nativo de AUMID/MSI/`tauri dev` e `<audio silent="true"/>`.
#[cfg(target_os = "linux")]
pub fn enviar_notificacao<R: Runtime>(
    _app: &AppHandle<R>,
    titulo: &str,
    corpo: &str,
    som: bool,
) -> Result<(), String> {
    let mut notif = notify_rust::Notification::new();
    notif
        .appname("AiUsageTrayAgent")
        .auto_icon()
        .summary(titulo)
        .body(corpo);
    if som {
        notif.hint(notify_rust::Hint::SoundName(
            "message-new-instant".to_string(),
        ));
    } else {
        notif.hint(notify_rust::Hint::SuppressSound(true));
    }
    notif.show().map(|_| ()).map_err(|error| error.to_string())
}

/// Dispara uma notificacao nativa do SO via `tauri-plugin-notification`.
#[cfg(not(target_os = "linux"))]
pub fn enviar_notificacao<R: Runtime>(
    app: &AppHandle<R>,
    titulo: &str,
    corpo: &str,
    som: bool,
) -> Result<(), String> {
    let mut builder = app.notification().builder().title(titulo).body(corpo);
    if som {
        #[cfg(target_os = "windows")]
        {
            builder = builder.sound("Default");
        }
        #[cfg(target_os = "macos")]
        {
            builder = builder.sound("default");
        }
    }
    builder.show().map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agora_fixo() -> DateTime<Utc> {
        parse_rfc3339("2026-12-04T15:00:00Z").unwrap()
    }

    const SAMPLE_CODEX_RESETS: &str = r#"{
        "credits": [
            {
                "id": "RateLimitResetCredit_aaa",
                "reset_type": "codex_rate_limits",
                "is_supported_by_plan": true,
                "status": "available",
                "granted_at": "2026-11-12T22:07:40Z",
                "expires_at": "2026-12-12T22:07:40Z",
                "redeem_started_at": null,
                "redeemed_at": null,
                "title": "Redefinição completa (semanal + 5 h)",
                "description": "Reset gratuito"
            },
            {
                "id": "RateLimitResetCredit_usado",
                "reset_type": "codex_rate_limits",
                "status": "redeemed",
                "granted_at": "2026-11-01T10:00:00Z",
                "expires_at": "2026-12-20T10:00:00Z",
                "redeemed_at": "2026-11-15T10:00:00Z",
                "title": "Ja usado"
            },
            {
                "id": "RateLimitResetCredit_vencido",
                "reset_type": "codex_rate_limits",
                "status": "available",
                "granted_at": "2026-10-01T10:00:00Z",
                "expires_at": "2026-11-01T10:00:00Z",
                "redeemed_at": null,
                "title": "Ja venceu"
            }
        ],
        "available_count": 1
    }"#;

    #[test]
    fn parse_codex_resets_filtra_usados_e_expirados() {
        let (ativos, count) = parse_codex_resets_json(
            SAMPLE_CODEX_RESETS,
            "codex:abc123",
            Some("Trabalho".to_string()),
            agora_fixo(),
        )
        .unwrap();
        assert_eq!(count, Some(1));
        assert_eq!(ativos.len(), 1);
        assert_eq!(ativos[0].id, "RateLimitResetCredit_aaa");
        assert_eq!(ativos[0].rotulo_conta.as_deref(), Some("Trabalho"));
        assert_eq!(ativos[0].provedor, "codex");
    }

    fn reset_fake(id: &str, expira_em: &str) -> ResetBonus {
        ResetBonus {
            id: id.to_string(),
            provedor: "codex".to_string(),
            chave_conta: "codex:1".to_string(),
            rotulo_conta: Some("Pessoal".to_string()),
            titulo: "Redefinição completa (semanal + 5 h)".to_string(),
            descricao: None,
            tipo: Some("codex_rate_limits".to_string()),
            status: "available".to_string(),
            concedido_em: Some("2026-11-10T00:00:00Z".to_string()),
            expira_em: Some(expira_em.to_string()),
        }
    }

    fn confirmar(estado: &mut ResetsNotifEstado, fila: &[NotificacaoPlanejada]) {
        for n in fila {
            for m in &n.marcos {
                marcar_enviado(estado, m.clone(), &[]);
            }
        }
    }

    #[test]
    fn primeiro_scan_nao_spamma_novo_reset_mas_avisa_se_perto_de_vencer() {
        let cfg = NotificacoesResetsConfig::default(); // 5 dias
        let mut estado = ResetsNotifEstado::default();
        let contas = vec![(
            "codex:1".to_string(),
            vec![
                reset_fake("r_longe", "2026-12-26T15:00:00Z"), // 22d
                reset_fake("r_perto", "2026-12-08T15:00:00Z"), // 4d
            ],
        )];

        let fila = planejar_notificacoes(agora_fixo(), &cfg, &mut estado, &contas);
        assert_eq!(fila.len(), 1);
        assert!(fila[0].titulo.contains("vence em 4 dias"));
        assert!(fila[0].som);
        confirmar(&mut estado, &fila);

        // Segundo ciclo identico nao repete nada.
        let fila2 = planejar_notificacoes(agora_fixo(), &cfg, &mut estado, &contas);
        assert!(fila2.is_empty());
    }

    #[test]
    fn novo_reset_apos_inicializacao_notifica_uma_vez() {
        let cfg = NotificacoesResetsConfig::default();
        let mut estado = ResetsNotifEstado {
            contas_inicializadas: vec!["codex:1".to_string()],
            enviados: vec![],
        };
        let contas = vec![(
            "codex:1".to_string(),
            vec![reset_fake("r_novo", "2026-12-28T15:00:00Z")],
        )];

        let fila = planejar_notificacoes(agora_fixo(), &cfg, &mut estado, &contas);
        assert_eq!(fila.len(), 1);
        assert!(fila[0].titulo.contains("Novo reset no Codex (Pessoal)"));

        // Se o envio falhar (nao confirmar), o ciclo seguinte tenta novamente.
        let fila_retry = planejar_notificacoes(agora_fixo(), &cfg, &mut estado, &contas);
        assert_eq!(fila_retry.len(), 1);

        // Apos confirmar envio bem-sucedido, nao repete.
        confirmar(&mut estado, &fila_retry);
        let fila2 = planejar_notificacoes(agora_fixo(), &cfg, &mut estado, &contas);
        assert!(fila2.is_empty());
    }

    #[test]
    fn lembrete_24h_suprime_aviso_de_5_dias_duplicado() {
        let cfg = NotificacoesResetsConfig {
            som: false,
            ..NotificacoesResetsConfig::default()
        };
        let mut estado = ResetsNotifEstado {
            contas_inicializadas: vec!["codex:1".to_string()],
            enviados: vec!["codex:1|r_urgente|recebido".to_string()],
        };
        let contas = vec![(
            "codex:1".to_string(),
            vec![reset_fake("r_urgente", "2026-12-05T03:00:00Z")], // 12h
        )];

        let fila = planejar_notificacoes(agora_fixo(), &cfg, &mut estado, &contas);
        assert_eq!(fila.len(), 1);
        assert!(fila[0].titulo.contains("vence em 12h"));
        assert!(!fila[0].som);
    }

    #[test]
    fn notificacoes_desligadas_nao_disparam_alertas() {
        let cfg = NotificacoesResetsConfig {
            habilitado: false,
            ..NotificacoesResetsConfig::default()
        };
        let mut estado = ResetsNotifEstado {
            contas_inicializadas: vec!["codex:1".to_string()],
            enviados: vec![],
        };
        let contas = vec![(
            "codex:1".to_string(),
            vec![reset_fake("r_urgente", "2026-12-05T03:00:00Z")],
        )];

        let fila = planejar_notificacoes(agora_fixo(), &cfg, &mut estado, &contas);
        assert!(fila.is_empty());
    }

    #[test]
    fn trocar_dias_antes_vencer_nao_duplica_aviso_ja_enviado() {
        let cfg5 = NotificacoesResetsConfig {
            dias_antes_vencer: 5,
            ..NotificacoesResetsConfig::default()
        };
        let cfg7 = NotificacoesResetsConfig {
            dias_antes_vencer: 7,
            ..NotificacoesResetsConfig::default()
        };
        let mut estado = ResetsNotifEstado {
            contas_inicializadas: vec!["codex:1".to_string()],
            enviados: vec!["codex:1|r1|recebido".to_string()],
        };
        let contas = vec![(
            "codex:1".to_string(),
            vec![reset_fake("r1", "2026-12-08T15:00:00Z")], // 4d
        )];

        let fila1 = planejar_notificacoes(agora_fixo(), &cfg5, &mut estado, &contas);
        assert_eq!(fila1.len(), 1);
        confirmar(&mut estado, &fila1);
        let fila2 = planejar_notificacoes(agora_fixo(), &cfg7, &mut estado, &contas);
        assert!(fila2.is_empty());
    }

    #[test]
    fn vencimento_menor_que_uma_hora_mostra_minutos() {
        let cfg = NotificacoesResetsConfig::default();
        let mut estado = ResetsNotifEstado {
            contas_inicializadas: vec!["codex:1".to_string()],
            enviados: vec!["codex:1|r_min|recebido".to_string()],
        };
        let contas = vec![(
            "codex:1".to_string(),
            vec![reset_fake("r_min", "2026-12-04T15:25:00Z")], // 25min
        )];

        let fila = planejar_notificacoes(agora_fixo(), &cfg, &mut estado, &contas);
        assert_eq!(fila.len(), 1);
        assert!(fila[0].titulo.contains("vence em 25min"));
    }

    #[test]
    fn parse_codex_trata_redeemed_vazio_e_rejeita_expires_invalido() {
        let raw = r#"{
            "credits": [
                {
                    "id": "ok_vazio",
                    "status": "available",
                    "redeemed_at": "",
                    "expires_at": "2026-12-10T00:00:00Z",
                    "title": "Valido"
                },
                {
                    "id": "data_invalida",
                    "status": "available",
                    "expires_at": "nao-e-data",
                    "title": "Invalido"
                }
            ]
        }"#;
        let (ativos, _) = parse_codex_resets_json(raw, "codex:1", None, agora_fixo()).unwrap();
        assert_eq!(ativos.len(), 1);
        assert_eq!(ativos[0].id, "ok_vazio");
    }

    #[test]
    fn snapshot_filtra_contas_removidas_e_ordena_por_expiracao() {
        let estado = EstadoResets::default();
        {
            let mut guard = estado.por_conta.lock().unwrap();
            guard.insert(
                "codex:a".to_string(),
                CacheContaResets {
                    resets: vec![
                        reset_fake("r_longe", "2026-12-26T15:00:00Z"),
                        reset_fake("r_perto", "2026-12-09T15:00:00Z"),
                    ],
                    ultimo_count_conhecido: Some(2),
                    ultima_coleta_em: Some(Instant::now()),
                    ultima_falha_em: None,
                    atualizado_em: Some("2026-12-04T15:00:00Z".to_string()),
                    coletado_com_sucesso: true,
                },
            );
            guard.insert(
                "codex:removida".to_string(),
                CacheContaResets {
                    resets: vec![reset_fake("r_fantasma", "2026-12-06T15:00:00Z")],
                    ultimo_count_conhecido: Some(1),
                    ultima_coleta_em: Some(Instant::now()),
                    ultima_falha_em: None,
                    atualizado_em: Some("2026-12-04T15:00:00Z".to_string()),
                    coletado_com_sucesso: true,
                },
            );
        }
        let mut rotulos = BTreeMap::new();
        rotulos.insert("codex:a".to_string(), Some("Novo Apelido".to_string()));
        let snap = estado.snapshot_para_ui(&rotulos, 5, agora_fixo());
        assert_eq!(snap["totalDisponiveis"].as_u64(), Some(2));
        let lista = snap["resets"].as_array().unwrap();
        assert_eq!(lista[0]["id"].as_str(), Some("r_perto"));
        assert_eq!(lista[0]["rotuloConta"].as_str(), Some("Novo Apelido"));
        assert_eq!(lista[1]["id"].as_str(), Some("r_longe"));
    }

    #[test]
    fn backoff_em_falha_evita_revalidar_todo_ciclo() {
        let cache = CacheContaResets {
            ultima_falha_em: Some(Instant::now()),
            ..CacheContaResets::default()
        };
        assert!(!precisa_revalidar(Some(&cache), Some(1)));
    }

    #[test]
    fn rotacao_de_enviados_preserva_marcos_de_resets_ativos() {
        let mut estado = ResetsNotifEstado::default();
        marcar_enviado(
            &mut estado,
            "codex:1|ativo|recebido".to_string(),
            &["ativo"],
        );
        for i in 0..MAX_ENVIADOS_HISTORICO + 10 {
            marcar_enviado(
                &mut estado,
                format!("codex:1|antigo_{i}|recebido"),
                &["ativo"],
            );
        }
        assert!(estado.enviados.len() <= MAX_ENVIADOS_HISTORICO);
        assert!(ja_enviado(&estado, "codex:1|ativo|recebido"));
    }
}
