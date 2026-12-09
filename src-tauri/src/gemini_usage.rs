// Coleta de uso da assinatura Google AI Pro/Ultra via Antigravity CLI (`agy usage --json`).
//
// Usa o subcomando oficial do CLI (`agy usage --json`), que devolve as cotas de
// sessao (5h) e semanal (weekly) ja' autenticadas na conta ativa do `agy` — sem
// precisar manter OAuth paralelo nem segredos de cliente no repositorio.
//
// O `agy` devolve grupos separados (ex.: "Gemini Models" e "Claude and GPT
// models"); `grupo` escolhe qual deles entra no card ("gemini", "terceiros" ou
// "maior", pegando o maior consumo entre todos os grupos).

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use chrono::Utc;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{UsageMetric, STATUS_SEM_LIMITES};

pub const GRUPO_GEMINI: &str = "gemini";
pub const GRUPO_TERCEIROS: &str = "terceiros";
pub const GRUPO_MAIOR: &str = "maior";

/// Tempo maximo aguardando `agy usage --json`. Passou disso, o processo e'
/// encerrado e a coleta vira erro (evita travar o ciclo de coleta).
const CLI_TIMEOUT: Duration = Duration::from_secs(20);

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Normaliza o seletor de grupo de cota ("gemini", "terceiros" ou "maior").
pub fn normalize_grupo(value: &str) -> String {
    match value.trim().to_ascii_lowercase().as_str() {
        GRUPO_TERCEIROS | "3p" | "claude" | "gpt" => GRUPO_TERCEIROS.to_string(),
        GRUPO_MAIOR | "max" | "todos" => GRUPO_MAIOR.to_string(),
        _ => GRUPO_GEMINI.to_string(),
    }
}

/// Locais padrao de instalacao do `agy` (alem do `PATH`), para funcionar tambem
/// quando o app sobe pelo autostart com um `PATH` reduzido.
fn caminhos_padrao_cli() -> Vec<PathBuf> {
    let mut candidatos = Vec::new();
    #[cfg(target_os = "windows")]
    {
        if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
            let base = PathBuf::from(&local_app_data);
            candidatos.push(base.join("agy").join("bin").join("agy.exe"));
            candidatos.push(
                base.join("Programs")
                    .join("antigravity-cli")
                    .join("agy.exe"),
            );
            candidatos.push(base.join("antigravity-cli").join("agy.exe"));
        }
        if let Ok(user_profile) = std::env::var("USERPROFILE") {
            let home = PathBuf::from(&user_profile);
            candidatos.push(
                home.join(".gemini")
                    .join("antigravity-cli")
                    .join("bin")
                    .join("agy.exe"),
            );
            candidatos.push(home.join(".local").join("bin").join("agy.exe"));
        }
        if let Ok(app_data) = std::env::var("APPDATA") {
            let base = PathBuf::from(&app_data);
            candidatos.push(base.join("npm").join("agy.cmd"));
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        if let Ok(home) = std::env::var("HOME") {
            let home = PathBuf::from(&home);
            candidatos.push(
                home.join(".gemini")
                    .join("antigravity-cli")
                    .join("bin")
                    .join("agy"),
            );
            candidatos.push(home.join(".local").join("bin").join("agy"));
        }
        candidatos.push(PathBuf::from("/usr/local/bin/agy"));
        candidatos.push(PathBuf::from("/opt/homebrew/bin/agy"));
    }
    candidatos
}

fn localizar_no_path(nome: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        #[cfg(target_os = "windows")]
        {
            for ext in ["exe", "cmd", "bat"] {
                let candidato = dir.join(format!("{nome}.{ext}"));
                if candidato.is_file() {
                    return Some(candidato);
                }
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            let candidato = dir.join(nome);
            if candidato.is_file() {
                return Some(candidato);
            }
        }
    }
    None
}

/// Resolve o executavel do `agy`: caminho explicito (se preenchido), depois
/// locais padrao de instalacao e por fim o `PATH`.
pub fn resolve_cli(caminho_cli: &str) -> Option<PathBuf> {
    let explicito = caminho_cli.trim();
    if !explicito.is_empty() {
        let path = PathBuf::from(explicito);
        if path.is_file() {
            return Some(std::path::absolute(&path).unwrap_or(path));
        }
        return None;
    }
    for candidato in caminhos_padrao_cli() {
        if candidato.is_file() {
            return Some(candidato);
        }
    }
    localizar_no_path("agy")
}

/// Status do CLI `agy` para exibir na aba Gemini das Configuracoes (sem executar o CLI).
pub fn cli_status(caminho_cli: &str) -> Value {
    match resolve_cli(caminho_cli) {
        Some(path) => json!({
            "installed": true,
            "path": path.to_string_lossy(),
        }),
        None => json!({
            "installed": false,
            "path": Value::Null,
        }),
    }
}

fn drena_pipe<R: Read + Send + 'static>(pipe: Option<R>) -> Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut reader) = pipe {
            let _ = reader.read_to_end(&mut buf);
        }
        let _ = tx.send(buf);
    });
    rx
}

fn ler_pipe_com_prazo(rx: Receiver<Vec<u8>>, deadline: Instant) -> Result<Vec<u8>, ()> {
    let restante = deadline.saturating_duration_since(Instant::now());
    rx.recv_timeout(restante).map_err(|_| ())
}

fn matar_arvore(child: &mut Child) {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        let _ = Command::new("taskkill")
            .args(["/F", "/T", "/PID", &child.id().to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .status();
    }
    #[cfg(unix)]
    {
        let _ = Command::new("kill")
            .args(["-KILL", "--", &format!("-{}", child.id())])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Monta um `Command` para o `agy` com o auto-updater em segundo plano desabilitado.
///
/// Sem essa variavel, o `agy` dispara `--bg-updater` a cada 15 minutos mesmo em
/// chamadas headless (`usage --json`, `-p`, `conversations clean`), e no Windows
/// o updater invoca `agy --version` sem `CREATE_NO_WINDOW`, fazendo uma janela
/// de console piscar na tela.
pub(crate) fn novo_comando_agy(bin: &Path) -> Command {
    let mut command = Command::new(bin);
    command.env("AGY_CLI_DISABLE_AUTO_UPDATE", "true");
    command
}

fn executar_agy(bin: &Path) -> Result<String, String> {
    let mut command = novo_comando_agy(bin);
    command
        .args(["usage", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }

    let mut child = command.spawn().map_err(|error| {
        format!(
            "Não foi possível executar o Antigravity CLI ({}): {error}",
            bin.display()
        )
    })?;

    let stdout_rx = drena_pipe(child.stdout.take());
    let stderr_rx = drena_pipe(child.stderr.take());

    let deadline = Instant::now() + CLI_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    matar_arvore(&mut child);
                    break Err(format!(
                        "Antigravity CLI (`agy usage`) não respondeu em {}s.",
                        CLI_TIMEOUT.as_secs()
                    ));
                }
                thread::sleep(Duration::from_millis(100));
            }
            Err(error) => break Err(format!("Falha ao aguardar `agy usage`: {error}")),
        }
    };

    let status = status?;
    // Aplica o mesmo prazo tambem a' leitura dos pipes: se um wrapper sair deixando
    // um processo filho com stdout/stderr herdados abertos, nao bloqueia o ciclo.
    let stdout_bytes = match ler_pipe_com_prazo(stdout_rx, deadline) {
        Ok(bytes) => bytes,
        Err(()) => {
            matar_arvore(&mut child);
            return Err(format!(
                "Antigravity CLI (`agy usage`) manteve a saída aberta além de {}s.",
                CLI_TIMEOUT.as_secs()
            ));
        }
    };
    let stderr_bytes = match ler_pipe_com_prazo(stderr_rx, deadline) {
        Ok(bytes) => bytes,
        Err(()) => {
            matar_arvore(&mut child);
            return Err(format!(
                "Antigravity CLI (`agy usage`) manteve a saída de erro aberta além de {}s.",
                CLI_TIMEOUT.as_secs()
            ));
        }
    };
    let stdout = String::from_utf8_lossy(&stdout_bytes).into_owned();
    let stderr = String::from_utf8_lossy(&stderr_bytes).into_owned();
    if !status.success() {
        let detalhe = if !stderr.trim().is_empty() {
            stderr.trim()
        } else {
            stdout.trim()
        };
        let trecho: String = detalhe.chars().take(240).collect();
        return if trecho.is_empty() {
            Err(format!("`agy usage` terminou com {status}."))
        } else {
            Err(format!("`agy usage` falhou ({status}): {trecho}"))
        };
    }

    Ok(stdout)
}

// ---- Parsing do JSON de `agy usage --json` ----------------------------------

#[derive(Debug, Deserialize)]
struct AgyOutput {
    status: Option<String>,
    command: Option<AgyCommand>,
}

#[derive(Debug, Deserialize)]
struct AgyCommand {
    data: Option<AgyUsageData>,
}

#[derive(Debug, Deserialize)]
struct AgyUsageData {
    groups: Option<Vec<AgyGroup>>,
}

#[derive(Debug, Deserialize)]
struct AgyGroup {
    #[serde(default)]
    name: String,
    #[serde(default)]
    buckets: Vec<AgyBucket>,
}

#[derive(Debug, Deserialize)]
struct AgyBucket {
    #[serde(default)]
    id: String,
    #[serde(default)]
    window: String,
    remaining_fraction: Option<f64>,
    reset_time: Option<String>,
}

#[derive(Debug, Clone)]
struct WindowSample {
    remaining_fraction: f64,
    reset_time: Option<String>,
}

fn round1(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

/// Trata `reset_time`: o `agy` devolve `"1970-01-01T00:00:00Z"` (Unix epoch)
/// quando a janela ainda nao foi aberta (uso em 0%). Nesses casos devolve `None`.
fn parse_reset_time(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() || trimmed.starts_with("1970-01-01") {
        return None;
    }
    Some(trimmed.to_string())
}

fn is_session_bucket(bucket: &AgyBucket) -> bool {
    let w = bucket.window.trim().to_ascii_lowercase();
    let id = bucket.id.trim().to_ascii_lowercase();
    w == "5h" || w == "session" || id.ends_with("-5h")
}

fn is_weekly_bucket(bucket: &AgyBucket) -> bool {
    let w = bucket.window.trim().to_ascii_lowercase();
    let id = bucket.id.trim().to_ascii_lowercase();
    w == "weekly" || w == "7d" || id.ends_with("-weekly")
}

fn is_gemini_group(group: &AgyGroup) -> bool {
    group.name.to_ascii_lowercase().contains("gemini")
        || group
            .buckets
            .iter()
            .any(|b| b.id.to_ascii_lowercase().starts_with("gemini"))
}

fn is_third_party_group(group: &AgyGroup) -> bool {
    let name = group.name.to_ascii_lowercase();
    name.contains("claude")
        || name.contains("gpt")
        || group
            .buckets
            .iter()
            .any(|b| b.id.to_ascii_lowercase().starts_with("3p"))
}

fn extract_from_group(group: &AgyGroup) -> (Option<WindowSample>, Option<WindowSample>) {
    let mut sessao = None;
    let mut semanal = None;
    for bucket in &group.buckets {
        let Some(frac) = bucket.remaining_fraction else {
            continue;
        };
        let sample = WindowSample {
            remaining_fraction: frac.clamp(0.0, 1.0),
            reset_time: parse_reset_time(bucket.reset_time.as_deref()),
        };
        if is_session_bucket(bucket) && sessao.is_none() {
            sessao = Some(sample);
        } else if is_weekly_bucket(bucket) && semanal.is_none() {
            semanal = Some(sample);
        }
    }
    (sessao, semanal)
}

fn pick_more_used(current: Option<WindowSample>, candidate: WindowSample) -> Option<WindowSample> {
    match current {
        None => Some(candidate),
        Some(prev) => {
            if candidate.remaining_fraction < prev.remaining_fraction {
                Some(candidate)
            } else {
                Some(prev)
            }
        }
    }
}

pub(crate) fn parse_usage_json(
    raw: &str,
    usuario: &str,
    grupo: &str,
) -> Result<UsageMetric, String> {
    // O CLI pode escrever linhas de log antes do JSON em casos raros; procura o
    // primeiro `{` se a saida inteira nao parsear direto.
    let parsed: AgyOutput = serde_json::from_str(raw.trim())
        .or_else(|first_err| {
            raw.find('{')
                .ok_or(first_err)
                .and_then(|idx| serde_json::from_str(raw[idx..].trim()))
        })
        .map_err(|error| format!("Resposta inválida do `agy usage --json`: {error}"))?;

    if let Some(status) = parsed.status.as_deref() {
        if !status.eq_ignore_ascii_case("SUCCESS") {
            return Err(format!(
                "Antigravity CLI retornou status '{status}'. Verifique o login do `agy`."
            ));
        }
    }

    let groups = parsed
        .command
        .and_then(|cmd| cmd.data)
        .and_then(|data| data.groups)
        .ok_or_else(|| {
            "Resposta inesperada do `agy usage --json` (campo `command.data.groups` ausente)."
                .to_string()
        })?;

    if groups.is_empty() {
        return Ok(UsageMetric {
            usuario: usuario.to_string(),
            ferramenta: "gemini".to_string(),
            uso_percentual: None,
            restante_percentual: None,
            status: STATUS_SEM_LIMITES.to_string(),
            coletado_em: Utc::now().to_rfc3339(),
            reset_em: None,
            erro: None,
            uso_percentual_7d: None,
            restante_percentual_7d: None,
            reset_em_7d: None,
            leitura_codex: None,
            resets_disponiveis_codex: None,
        });
    }

    let (sessao, semanal) = match normalize_grupo(grupo).as_str() {
        GRUPO_MAIOR => {
            let mut s = None;
            let mut w = None;
            for group in &groups {
                let (gs, gw) = extract_from_group(group);
                if let Some(gs) = gs {
                    s = pick_more_used(s, gs);
                }
                if let Some(gw) = gw {
                    w = pick_more_used(w, gw);
                }
            }
            (s, w)
        }
        GRUPO_TERCEIROS => {
            let group = groups
                .iter()
                .find(|g| is_third_party_group(g))
                .ok_or_else(|| {
                    "Grupo 'Modelos Claude e GPT' não disponível na resposta do `agy usage`."
                        .to_string()
                })?;
            extract_from_group(group)
        }
        _ => {
            let group = groups.iter().find(|g| is_gemini_group(g)).ok_or_else(|| {
                "Grupo 'Modelos Gemini' não disponível na resposta do `agy usage`.".to_string()
            })?;
            extract_from_group(group)
        }
    };

    let (uso_percentual, restante_percentual, reset_em) = match sessao {
        Some(w) => {
            let restante = round1(w.remaining_fraction * 100.0);
            let uso = round1((1.0 - w.remaining_fraction) * 100.0);
            (Some(uso), Some(restante), w.reset_time)
        }
        None => (None, None, None),
    };

    let (uso_percentual_7d, restante_percentual_7d, reset_em_7d) = match semanal {
        Some(w) => {
            let restante = round1(w.remaining_fraction * 100.0);
            let uso = round1((1.0 - w.remaining_fraction) * 100.0);
            (Some(uso), Some(restante), w.reset_time)
        }
        None => (None, None, None),
    };

    if uso_percentual.is_none() && uso_percentual_7d.is_none() {
        return Ok(UsageMetric {
            usuario: usuario.to_string(),
            ferramenta: "gemini".to_string(),
            uso_percentual: None,
            restante_percentual: None,
            status: STATUS_SEM_LIMITES.to_string(),
            coletado_em: Utc::now().to_rfc3339(),
            reset_em: None,
            erro: None,
            uso_percentual_7d: None,
            restante_percentual_7d: None,
            reset_em_7d: None,
            leitura_codex: None,
            resets_disponiveis_codex: None,
        });
    }

    Ok(UsageMetric {
        usuario: usuario.to_string(),
        ferramenta: "gemini".to_string(),
        uso_percentual,
        restante_percentual,
        status: "ok".to_string(),
        coletado_em: Utc::now().to_rfc3339(),
        reset_em,
        erro: None,
        uso_percentual_7d,
        restante_percentual_7d,
        reset_em_7d,
        leitura_codex: None,
        resets_disponiveis_codex: None,
    })
}

/// Coleta a metrica do Gemini executando `agy usage --json`, na mesma cadencia
/// (`intervaloSegundos`) dos demais provedores.
pub fn collect(usuario: &str, grupo: &str, caminho_cli: &str) -> Result<UsageMetric, String> {
    let grupo_norm = normalize_grupo(grupo);
    let caminho_norm = caminho_cli.trim();
    let bin = resolve_cli(caminho_norm).ok_or_else(|| {
        "Antigravity CLI (`agy`) não encontrado. Instale o CLI ou informe o caminho em contas.json."
            .to_string()
    })?;
    let raw = executar_agy(&bin)?;
    parse_usage_json(&raw, usuario, &grupo_norm)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_JSON: &str = r#"{
        "conversation_id": "",
        "status": "SUCCESS",
        "command": {
            "name": "usage",
            "data": {
                "groups": [
                    {
                        "name": "Gemini Models",
                        "buckets": [
                            {
                                "id": "gemini-weekly",
                                "name": "Weekly Limit Remaining",
                                "window": "weekly",
                                "remaining_fraction": 0.955337643623352,
                                "reset_time": "2026-12-11T13:31:33Z"
                            },
                            {
                                "id": "gemini-5h",
                                "name": "Five Hour Limit Remaining",
                                "window": "5h",
                                "remaining_fraction": 0.8864173889160156,
                                "reset_time": "2026-12-04T18:31:33Z"
                            }
                        ]
                    },
                    {
                        "name": "Claude and GPT models",
                        "buckets": [
                            {
                                "id": "3p-weekly",
                                "name": "Weekly Limit Remaining",
                                "window": "weekly",
                                "remaining_fraction": 1,
                                "reset_time": "1970-01-01T00:00:00Z"
                            },
                            {
                                "id": "3p-5h",
                                "name": "Five Hour Limit Remaining",
                                "window": "5h",
                                "remaining_fraction": 0.5,
                                "reset_time": "2026-12-04T19:00:00Z"
                            }
                        ]
                    }
                ]
            }
        }
    }"#;

    #[test]
    fn parse_grupo_gemini_padrao() {
        let metric = parse_usage_json(SAMPLE_JSON, "teste", "gemini").unwrap();
        assert_eq!(metric.ferramenta, "gemini");
        assert_eq!(metric.status, "ok");
        assert_eq!(metric.uso_percentual, Some(11.4));
        assert_eq!(metric.restante_percentual, Some(88.6));
        assert_eq!(metric.reset_em.as_deref(), Some("2026-12-04T18:31:33Z"));
        assert_eq!(metric.uso_percentual_7d, Some(4.5));
        assert_eq!(metric.restante_percentual_7d, Some(95.5));
        assert_eq!(metric.reset_em_7d.as_deref(), Some("2026-12-11T13:31:33Z"));
    }

    #[test]
    fn parse_grupo_terceiros_ignora_reset_epoch() {
        let metric = parse_usage_json(SAMPLE_JSON, "teste", "terceiros").unwrap();
        assert_eq!(metric.uso_percentual, Some(50.0));
        assert_eq!(metric.reset_em.as_deref(), Some("2026-12-04T19:00:00Z"));
        assert_eq!(metric.uso_percentual_7d, Some(0.0));
        assert_eq!(metric.restante_percentual_7d, Some(100.0));
        assert_eq!(metric.reset_em_7d, None);
    }

    #[test]
    fn parse_grupo_maior_escolhe_maior_consumo_por_janela() {
        let metric = parse_usage_json(SAMPLE_JSON, "teste", "maior").unwrap();
        // 5h: 50% (3p) > 11.4% (gemini)
        assert_eq!(metric.uso_percentual, Some(50.0));
        assert_eq!(metric.reset_em.as_deref(), Some("2026-12-04T19:00:00Z"));
        // weekly: 4.5% (gemini) > 0% (3p)
        assert_eq!(metric.uso_percentual_7d, Some(4.5));
        assert_eq!(metric.reset_em_7d.as_deref(), Some("2026-12-11T13:31:33Z"));
    }

    #[test]
    fn parse_sem_grupos_retorna_sem_limites() {
        let raw = r#"{"status":"SUCCESS","command":{"name":"usage","data":{"groups":[]}}}"#;
        let metric = parse_usage_json(raw, "teste", "gemini").unwrap();
        assert_eq!(metric.status, STATUS_SEM_LIMITES);
        assert!(metric.uso_percentual.is_none());
        assert!(metric.uso_percentual_7d.is_none());
    }

    #[test]
    fn parse_status_erro_retorna_err() {
        let raw = r#"{"status":"ERROR","command":null}"#;
        assert!(parse_usage_json(raw, "teste", "gemini").is_err());
    }

    #[test]
    fn parse_grupo_ausente_nao_faz_fallback_silencioso() {
        let so_gemini = r#"{
            "status": "SUCCESS",
            "command": {
                "name": "usage",
                "data": {
                    "groups": [{
                        "name": "Gemini Models",
                        "buckets": [{
                            "id": "gemini-5h",
                            "window": "5h",
                            "remaining_fraction": 0.8,
                            "reset_time": "2026-12-04T18:31:33Z"
                        }]
                    }]
                }
            }
        }"#;
        assert!(parse_usage_json(so_gemini, "teste", "terceiros").is_err());
    }

    #[test]
    fn parse_json_sem_groups_retorna_erro() {
        assert!(parse_usage_json("{}", "teste", "gemini").is_err());
        assert!(parse_usage_json(
            r#"{"status":"SUCCESS","command":{"data":{}}}"#,
            "teste",
            "gemini"
        )
        .is_err());
    }

    #[test]
    fn novo_comando_agy_desabilita_auto_update() {
        let cmd = novo_comando_agy(Path::new("agy"));
        assert_eq!(cmd.get_program(), "agy");
        let envs: Vec<_> = cmd.get_envs().collect();
        assert!(envs.contains(&(
            std::ffi::OsStr::new("AGY_CLI_DISABLE_AUTO_UPDATE"),
            Some(std::ffi::OsStr::new("true"))
        )));
    }

    #[test]
    fn executar_agy_envia_disable_auto_update_e_argumentos_esperados() {
        let base = std::env::temp_dir().join(format!(
            "ai-usage-tray-agent-teste-agy-usage-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("criar pasta do teste");
        let registro = base.join("chamada.txt");

        #[cfg(target_os = "windows")]
        let falso = {
            let path = base.join("agy-falso.cmd");
            let script = format!(
                "@echo off\r\n\
                 echo env=%AGY_CLI_DISABLE_AUTO_UPDATE% args=%*>>\"{}\"\r\n\
                 echo {{\"status\":\"SUCCESS\",\"command\":{{\"name\":\"usage\",\"data\":{{\"groups\":[]}}}}}}\r\n",
                registro.display()
            );
            std::fs::write(&path, script).expect("gravar agy falso");
            path
        };

        #[cfg(unix)]
        let falso = {
            use std::os::unix::fs::PermissionsExt;
            let path = base.join("agy-falso.sh");
            let script = format!(
                "#!/bin/sh\n\
                 printf 'env=%s args=%s\\n' \"$AGY_CLI_DISABLE_AUTO_UPDATE\" \"$*\" >> \"{}\"\n\
                 printf '{{\"status\":\"SUCCESS\",\"command\":{{\"name\":\"usage\",\"data\":{{\"groups\":[]}}}}}}\\n'\n",
                registro.display()
            );
            std::fs::write(&path, script).expect("gravar agy falso");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .expect("dar permissao de execucao ao agy falso");
            path
        };

        let saida = executar_agy(&falso).expect("executar agy falso");
        assert!(saida.contains("\"SUCCESS\""), "saida inesperada: {saida}");

        let gravado = std::fs::read_to_string(&registro).expect("ler registro da chamada");
        let _ = std::fs::remove_dir_all(&base);

        assert!(
            gravado.contains("env=true"),
            "executar_agy nao propagou AGY_CLI_DISABLE_AUTO_UPDATE=true: {gravado}"
        );
        assert!(
            gravado.contains("usage --json"),
            "executar_agy nao passou `usage --json`: {gravado}"
        );
    }
}
