// Varias contas por provedor (Claude e Codex).
//
// Compatibilidade com a versao anterior, que so' conhece uma conta por provedor e
// pode rodar na mesma maquina (mesmo config_dir):
// - a conta PRINCIPAL de cada provedor mora no arquivo legado (`claude-auth.json` /
//   `codex-auth.json`), no formato de sempre. A versao antiga continua lendo e
//   renovando esse arquivo e enxerga so' a principal;
// - as contas EXTRAS moram em `contas/<provedor>/<id>.json`, no mesmo formato, numa
//   pasta que a versao antiga nem conhece;
// - o que e' por conta (apelido, ordem dos cards) fica em `contas.json`, tambem
//   invisivel para ela. O `config.json` NAO ganha campo novo: a versao antiga o
//   regrava so' com os campos que conhece e apagaria qualquer campo novo em ~1s.
//
// O id de uma conta e' um hash da identidade (org + e-mail no Claude, account_id +
// e-mail no Codex), nao um numero guardado em algum lugar. A mesma conta tem a
// mesma chave esteja ela no arquivo legado ou em `contas/`, entao promover/rebaixar
// e' so' trocar arquivos de lugar, e reconectar a mesma conta cai na mesma chave (nao
// duplica). Credenciais nunca sao copiadas, so' movidas: no Codex o refresh_token e'
// rotativo, e duas copias do mesmo token se invalidam na primeira renovacao.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{claude_auth, codex_auth};

/// Arquivo com as preferencias por conta (apelido, ordem). So' esta versao o le'.
const ARQUIVO_PREFS: &str = "contas.json";

/// Quantas contas cada provedor aceita. Limite de design, nao tecnico: as telas
/// foram pensadas para ate' duas. O frontend espelha o valor em `settings.ts`
/// (`MAX_CONTAS_POR_PROVEDOR`) para esconder o "Adicionar conta".
pub const MAX_CONTAS_POR_PROVEDOR: usize = 2;

/// Tamanho maximo do apelido, em caracteres: curto o bastante para caber inteiro
/// no seletor do Dashboard Codex e nos cards do "Uso atual". O frontend espelha o
/// valor em `settings.ts` (`MAX_APELIDO`), no `maxlength` do campo.
pub const MAX_APELIDO: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Provedor {
    Claude,
    Codex,
    Gemini,
}

impl Provedor {
    pub const TODOS: [Provedor; 3] = [Provedor::Claude, Provedor::Codex, Provedor::Gemini];

    /// Chave do provedor ("claude"/"codex"/"gemini"), a mesma de `providers.ordem`, do
    /// `ferramenta` das metricas e do prefixo das chaves de conta.
    pub fn chave(self) -> &'static str {
        match self {
            Provedor::Claude => "claude",
            Provedor::Codex => "codex",
            Provedor::Gemini => "gemini",
        }
    }

    pub fn nome(self) -> &'static str {
        match self {
            Provedor::Claude => "Claude",
            Provedor::Codex => "Codex",
            Provedor::Gemini => "Gemini",
        }
    }

    /// Provedor de uma chave de conta (`"claude:ab12"`) ou de provedor (`"claude"`).
    pub fn da_chave(chave: &str) -> Option<Self> {
        match chave.split(':').next()? {
            "claude" => Some(Provedor::Claude),
            "codex" => Some(Provedor::Codex),
            "gemini" => Some(Provedor::Gemini),
            _ => None,
        }
    }

    /// Arquivo legado de credenciais, que guarda a conta principal.
    pub fn arquivo_principal(self, config_dir: &Path) -> PathBuf {
        match self {
            Provedor::Claude => claude_auth::auth_file(config_dir),
            Provedor::Codex => codex_auth::auth_file(config_dir),
            Provedor::Gemini => config_dir.join("gemini-auth.json"),
        }
    }

    fn pasta_extras(self, config_dir: &Path) -> PathBuf {
        config_dir.join("contas").join(self.chave())
    }

    /// Identidade (base do id) e e-mail do login gravado em `arquivo`. `None` =
    /// arquivo ausente ou sem login valido.
    fn identidade(self, arquivo: &Path) -> Option<(String, Option<String>)> {
        match self {
            Provedor::Claude => claude_auth::identity(arquivo),
            Provedor::Codex => codex_auth::identity(arquivo),
            // O Gemini usa a sessao ativa do Antigravity CLI (`agy usage --json`),
            // sem arquivos de credenciais proprios.
            Provedor::Gemini => None,
        }
    }
}

/// Uma conta conectada, com o arquivo onde estao as credenciais dela.
#[derive(Debug, Clone)]
pub struct Conta {
    /// `"<provedor>:<id>"`: chave usada no snapshot, na ordem dos cards e nas prefs.
    pub chave: String,
    pub arquivo: PathBuf,
    pub principal: bool,
    pub email: Option<String>,
}

/// Chave da conta a partir da identidade devolvida pelo modulo de login.
pub fn chave_da_identidade(provedor: Provedor, identidade: &str) -> String {
    let hash = Sha256::digest(identidade.as_bytes());
    let hex: String = hash
        .iter()
        .take(6)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("{}:{hex}", provedor.chave())
}

fn sufixo(chave: &str) -> &str {
    chave.split_once(':').map(|(_, id)| id).unwrap_or(chave)
}

/// Serializa quem mexe nos arquivos de conta: a listagem acerta o disco (move e
/// apaga arquivos), e ela roda tanto no ciclo de coleta quanto nos comandos da UI.
fn trava() -> MutexGuard<'static, ()> {
    static TRAVA: OnceLock<Mutex<()>> = OnceLock::new();
    TRAVA
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Grava por arquivo temporario + rename, para que um leitor concorrente nunca
/// veja o arquivo pela metade (a listagem roda em paralelo com a coleta, que
/// regrava credenciais).
pub fn gravar_atomico(caminho: &Path, conteudo: &str) -> Result<(), String> {
    if let Some(pasta) = caminho.parent() {
        fs::create_dir_all(pasta)
            .map_err(|error| format!("Falha ao criar diretório {}: {error}", pasta.display()))?;
    }
    let mut temporario = caminho.as_os_str().to_owned();
    temporario.push(".tmp");
    let temporario = PathBuf::from(temporario);
    fs::write(&temporario, conteudo)
        .map_err(|error| format!("Falha ao gravar {}: {error}", temporario.display()))?;
    fs::rename(&temporario, caminho)
        .map_err(|error| format!("Falha ao gravar {}: {error}", caminho.display()))
}

fn ler_conta(provedor: Provedor, arquivo: &Path, principal: bool) -> Option<Conta> {
    let (identidade, email) = provedor.identidade(arquivo)?;
    Some(Conta {
        chave: chave_da_identidade(provedor, &identidade),
        arquivo: arquivo.to_path_buf(),
        principal,
        email,
    })
}

fn extras_no_disco(provedor: Provedor, config_dir: &Path) -> Vec<Conta> {
    let Ok(entradas) = fs::read_dir(provedor.pasta_extras(config_dir)) else {
        return Vec::new();
    };
    let mut arquivos: Vec<PathBuf> = entradas
        .filter_map(Result::ok)
        .map(|entrada| entrada.path())
        .filter(|caminho| caminho.extension().is_some_and(|ext| ext == "json"))
        .collect();
    arquivos.sort();
    arquivos
        .iter()
        .filter_map(|arquivo| ler_conta(provedor, arquivo, false))
        .collect()
}

/// Contas do provedor: a principal primeiro, depois as extras. Antes de listar,
/// acerta o disco:
/// - extra com a mesma chave da principal (a versao antiga reconectou nessa
///   conta): a extra sai, porque a do arquivo legado e' a mais recente;
/// - extras repetidas entre si: fica a primeira;
/// - sem arquivo legado (a versao antiga desconectou, ou a principal foi
///   removida): a primeira extra e' movida para la' e vira a principal.
///
/// A promocao exige que o arquivo legado NAO EXISTA. Um legado ilegivel pode estar
/// no meio de uma gravacao (da versao antiga, por exemplo), e sobrescreve-lo
/// perderia a principal.
pub fn listar(config_dir: &Path, provedor: Provedor) -> Vec<Conta> {
    let _trava = trava();
    listar_sem_trava(config_dir, provedor)
}

fn listar_sem_trava(config_dir: &Path, provedor: Provedor) -> Vec<Conta> {
    let legado = provedor.arquivo_principal(config_dir);
    let mut principal = ler_conta(provedor, &legado, true);
    let mut extras: Vec<Conta> = Vec::new();
    for conta in extras_no_disco(provedor, config_dir) {
        let repetida = principal.as_ref().is_some_and(|p| p.chave == conta.chave)
            || extras.iter().any(|extra| extra.chave == conta.chave);
        if repetida {
            let _ = fs::remove_file(&conta.arquivo);
            continue;
        }
        extras.push(conta);
    }
    if principal.is_none() && !legado.exists() && !extras.is_empty() {
        let promovida = extras.remove(0);
        if fs::rename(&promovida.arquivo, &legado).is_ok() {
            principal = Some(Conta {
                arquivo: legado,
                principal: true,
                ..promovida
            });
        } else {
            extras.insert(0, promovida);
        }
    }
    principal.into_iter().chain(extras).collect()
}

/// Onde gravar um login recem-feito, pela identidade da conta: no arquivo da
/// conta que ja' tem essa chave (reconectar nao duplica), no arquivo legado se o
/// provedor ainda nao tem principal, ou num arquivo novo em `contas/`. Erro se a
/// conta e' nova e o provedor ja' tem `MAX_CONTAS_POR_PROVEDOR` — reconectar uma
/// das existentes continua valendo.
pub fn destino_do_login(
    config_dir: &Path,
    provedor: Provedor,
    identidade: &str,
) -> Result<(PathBuf, String), String> {
    let _trava = trava();
    let chave = chave_da_identidade(provedor, identidade);
    let contas = listar_sem_trava(config_dir, provedor);
    if let Some(conta) = contas.iter().find(|conta| conta.chave == chave) {
        return Ok((conta.arquivo.clone(), chave));
    }
    if contas.len() >= MAX_CONTAS_POR_PROVEDOR {
        return Err(format!(
            "O {} aceita até {MAX_CONTAS_POR_PROVEDOR} contas. Remova uma para conectar outra.",
            provedor.nome()
        ));
    }
    let legado = provedor.arquivo_principal(config_dir);
    if !legado.exists() {
        return Ok((legado, chave));
    }
    let arquivo = provedor
        .pasta_extras(config_dir)
        .join(format!("{}.json", sufixo(&chave)));
    Ok((arquivo, chave))
}

/// Promove uma conta extra a principal: a principal atual vai para `contas/` e a
/// escolhida para o arquivo legado (que a versao antiga le').
pub fn tornar_principal(config_dir: &Path, chave: &str) -> Result<(), String> {
    let _trava = trava();
    let provedor =
        Provedor::da_chave(chave).ok_or_else(|| format!("Conta desconhecida: {chave}"))?;
    let contas = listar_sem_trava(config_dir, provedor);
    let alvo = contas
        .iter()
        .find(|conta| conta.chave == chave)
        .ok_or_else(|| "Conta não encontrada.".to_string())?;
    if alvo.principal {
        return Ok(());
    }
    let legado = provedor.arquivo_principal(config_dir);
    if let Some(atual) = contas.iter().find(|conta| conta.principal) {
        let destino = provedor
            .pasta_extras(config_dir)
            .join(format!("{}.json", sufixo(&atual.chave)));
        fs::create_dir_all(provedor.pasta_extras(config_dir))
            .map_err(|error| format!("Falha ao criar a pasta de contas: {error}"))?;
        fs::rename(&legado, &destino)
            .map_err(|error| format!("Falha ao mover a conta principal: {error}"))?;
    }
    // Se falhar aqui, o legado ficou vazio e a proxima listagem promove a primeira
    // extra: nenhuma credencial se perde.
    fs::rename(&alvo.arquivo, &legado)
        .map_err(|error| format!("Falha ao promover a conta: {error}"))
}

/// Remove a conta (apaga as credenciais dela) e suas preferencias. Se era a
/// principal, a proxima assume (ver `listar`).
pub fn remover(config_dir: &Path, chave: &str) -> Result<(), String> {
    let _trava = trava();
    let provedor =
        Provedor::da_chave(chave).ok_or_else(|| format!("Conta desconhecida: {chave}"))?;
    let contas = listar_sem_trava(config_dir, provedor);
    let conta = contas
        .iter()
        .find(|conta| conta.chave == chave)
        .ok_or_else(|| "Conta não encontrada.".to_string())?;
    match fs::remove_file(&conta.arquivo) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("Falha ao remover a conta: {error}")),
    }
    listar_sem_trava(config_dir, provedor);

    let mut prefs = ler_prefs_sem_trava(config_dir);
    let tinha = prefs.contas.remove(chave).is_some()
        || prefs.ordem.iter().any(|k| k == chave)
        || prefs.conta_na_barra.values().any(|k| k == chave)
        || prefs.conta_enviada.values().any(|k| k == chave);
    if tinha {
        prefs.ordem.retain(|k| k != chave);
        // A barra e o envio voltam a' principal do provedor.
        prefs.conta_na_barra.retain(|_, k| k != chave);
        prefs.conta_enviada.retain(|_, k| k != chave);
        gravar_prefs_sem_trava(config_dir, &prefs)?;
    }
    Ok(())
}

// ---- Preferencias por conta (`contas.json`) ---------------------------------

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Prefs {
    /// Preferencias de cada conta, pela chave `"<provedor>:<id>"`.
    pub contas: BTreeMap<String, PrefsConta>,
    /// Ordem dos cards da tela "Uso atual". Um provedor sem conta aparece com a
    /// chave dele ("claude"), que e' a do card de "nao conectado".
    pub ordem: Vec<String>,
    /// Conta que a barra de tarefas mostra, por provedor (`"claude"` -> chave). A
    /// barra mostra uma conta por provedor; sem escolha (ou se a escolhida sumiu),
    /// a principal.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub conta_na_barra: BTreeMap<String, String>,
    /// Conta enviada ao Loki, por provedor (`"claude"` -> chave). Vai uma conta por
    /// provedor (um stream por provedor, como na versao anterior); sem escolha (ou
    /// se a escolhida sumiu), a principal.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub conta_enviada: BTreeMap<String, String>,
    /// Sessao automatica do Codex: interruptor geral, modo e horarios (cada conta
    /// ainda e' ligada em `PrefsConta::sessao_auto`). Mora aqui, e nao no
    /// `config.json`, porque o formato do `config.json` nao pode mudar (ver o teste
    /// `config_json_mantem_o_formato_da_versao_anterior`). A versao anterior tambem
    /// regrava este arquivo so' com o que conhece; se isso acontecer, o recurso
    /// volta desligado, que e' o padrao seguro. Ausente = desligada.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sessao_auto_codex: Option<crate::SessaoAutoConfig>,
    /// Configuracoes do provedor Gemini (Antigravity CLI `agy usage --json`).
    /// Mora em `contas.json` para manter `config.json` compativel com a versao
    /// anterior (ver `config_json_mantem_o_formato_da_versao_anterior`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gemini: Option<GeminiConfig>,
    /// Preferencias de notificacao para resets bonus (banked/promocionais).
    /// Mora em `contas.json` para manter `config.json` compativel com versoes
    /// anteriores.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notificacoes_resets: Option<NotificacoesResetsConfig>,
    /// Historico de uso persistente (gravar? por quantos dias?). Mora em
    /// `contas.json` para manter `config.json` compativel com versoes anteriores.
    /// Se uma versao anterior regravar este arquivo sem ele, volta o padrao.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub historico: Option<HistoricoConfig>,
    /// Estado de deduplicacao das notificacoes de resets bonus ja enviadas.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resets_notif_estado: Option<ResetsNotifEstado>,
    /// Em quais monitores exibir o indicador da barra de tarefas do Windows.
    /// Mora em `contas.json` para manter `config.json` compativel com versoes
    /// anteriores.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub barra_monitores: Option<BarraMonitoresConfig>,
    /// Envio ao Loki dos tokens gastos por conta e pasta (`tokens_projeto`). Mora
    /// em `contas.json` para manter `config.json` compativel com versoes
    /// anteriores. Ausente = desligado (opt-in: expoe nomes de pastas).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub envio_tokens_projeto: Option<bool>,
}

/// Preferencia de monitores para o indicador da barra de tarefas do Windows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct BarraMonitoresConfig {
    /// `"principal"` (padrao), `"todos"` ou `"selecionados"`.
    pub modo: String,
    /// Identificadores dos monitores (ex.: `["\\\\.\\DISPLAY1", "\\\\.\\DISPLAY2"]`)
    /// quando `modo == "selecionados"`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub selecionados: Vec<String>,
}

impl Default for BarraMonitoresConfig {
    fn default() -> Self {
        Self {
            modo: "principal".to_string(),
            selecionados: Vec::new(),
        }
    }
}

impl BarraMonitoresConfig {
    pub fn normalizar(&mut self) {
        self.modo = match self.modo.trim().to_ascii_lowercase().as_str() {
            "todos" => "todos".to_string(),
            "selecionados" => "selecionados".to_string(),
            _ => "principal".to_string(),
        };
        let mut unicos: Vec<String> = Vec::new();
        for item in &self.selecionados {
            let limpo = item.trim();
            if !limpo.is_empty() && !unicos.iter().any(|x| x.eq_ignore_ascii_case(limpo)) {
                unicos.push(limpo.to_string());
            }
        }
        self.selecionados = unicos;
    }
}

/// Historico de uso persistente (ver `historico.rs`). Editado pela aba
/// "Histórico" das Configuracoes (comando `set_historico`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct HistoricoConfig {
    /// Grava a % de uso a cada coleta. Desligado, nada novo e' gravado, mas o que
    /// ja' existe continua visivel ate' sair da retencao.
    pub gravar: bool,
    /// Por quantos dias guardar. 0 = sem limite.
    pub retencao_dias: u32,
    /// Por quantos dias guardar as metricas dos Dashboards (tokens, mensagens,
    /// ferramentas, sessoes). 0 = sem limite; padrao 1 ano.
    pub retencao_dashboards_dias: u32,
}

/// Retencao padrao do historico: 1 ano.
const HISTORICO_RETENCAO_PADRAO_DIAS: u32 = 365;
/// Retencao maxima aceita (alem disso, use 0 = sem limite).
const HISTORICO_RETENCAO_MAX_DIAS: u32 = 3650;

impl Default for HistoricoConfig {
    fn default() -> Self {
        Self {
            gravar: true,
            retencao_dias: HISTORICO_RETENCAO_PADRAO_DIAS,
            retencao_dashboards_dias: HISTORICO_RETENCAO_PADRAO_DIAS,
        }
    }
}

impl HistoricoConfig {
    pub fn normalizar(&mut self) {
        self.retencao_dias = self.retencao_dias.min(HISTORICO_RETENCAO_MAX_DIAS);
        self.retencao_dashboards_dias = self
            .retencao_dashboards_dias
            .min(HISTORICO_RETENCAO_MAX_DIAS);
    }
}

/// Preferencias do usuario para notificacoes de resets bonus.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct NotificacoesResetsConfig {
    /// Interruptor geral das notificacoes de resets bonus.
    pub habilitado: bool,
    /// Avisar assim que um novo reset bonus aparecer na conta.
    pub ao_receber: bool,
    /// Avisar quando faltar `dias_antes_vencer` dias ou menos para expirar.
    pub antes_de_vencer: bool,
    /// Antecedencia do aviso de vencimento, em dias (1..=30; padrao 5).
    pub dias_antes_vencer: u32,
    /// Lembrete final quando faltar 24 horas ou menos para expirar.
    pub lembrete_24h: bool,
    /// Tocar som do sistema junto com a notificacao.
    pub som: bool,
}

impl Default for NotificacoesResetsConfig {
    fn default() -> Self {
        Self {
            habilitado: true,
            ao_receber: true,
            antes_de_vencer: true,
            dias_antes_vencer: 5,
            lembrete_24h: true,
            som: true,
        }
    }
}

impl NotificacoesResetsConfig {
    pub fn normalizar(&mut self) {
        self.dias_antes_vencer = self.dias_antes_vencer.clamp(1, 30);
    }
}

/// Estado persistido de deduplicacao das notificacoes de resets bonus.
/// Evita repetir alertas ja enviados ao reiniciar o app ou o computador.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ResetsNotifEstado {
    /// Chaves de contas cujo primeiro scan ja foi concluido (semeia resets
    /// pre-existentes sem disparar "novo reset" no primeiro boot).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub contas_inicializadas: Vec<String>,
    /// Marcos ja disparados no formato `"<chave_conta>|<reset_id>|<marco>"`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub enviados: Vec<String>,
}

/// Configuracoes do provedor Gemini (coleta via Antigravity CLI).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct GeminiConfig {
    /// Desligado por padrao para nao gerar erro em maquinas sem `agy` instalado.
    pub habilitado: bool,
    pub mostra_na_taskbar_windows: bool,
    pub mostra_no_widget: bool,
    pub enviar_loki: bool,
    /// Grupo de cota do `agy usage --json`: `"gemini"` (padrao), `"terceiros"` ou `"maior"`.
    pub grupo: String,
    /// Caminho opcional do executavel `agy`. Vazio = descobrir automaticamente.
    pub caminho_cli: String,
    /// Reabertura automatica da janela de sessao (5h) via `agy -p`.
    pub sessao_auto: crate::SessaoAutoConfig,
}

impl Default for GeminiConfig {
    fn default() -> Self {
        Self {
            habilitado: false,
            mostra_na_taskbar_windows: true,
            mostra_no_widget: false,
            enviar_loki: false,
            grupo: crate::gemini_usage::GRUPO_GEMINI.to_string(),
            caminho_cli: String::new(),
            sessao_auto: crate::SessaoAutoConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PrefsConta {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub apelido: Option<String>,
    /// `Some(false)`: a conta nao aparece no widget. Ausente = aparece, que e' o
    /// padrao (so' o "desligado" e' gravado). O provedor inteiro continua no
    /// `widget.mostraClaude/Codex` do config.json, que a versao antiga tambem le'.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mostra_no_widget: Option<bool>,
    /// `Some(false)`: a conta nao aparece na barra de tarefas. Ausente = aparece
    /// (quando nao ha' escolha legada em `conta_na_barra` para o provedor).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mostra_na_barra: Option<bool>,
    /// `Some(true)`: a sessao automatica abre a janela de 5h desta conta (so' o
    /// Codex usa, por conta). Ausente = desligada: a funcao gasta cota da conta,
    /// entao so' roda com opt-in explicito.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sessao_auto: Option<bool>,
}

impl Prefs {
    pub fn apelido(&self, chave: &str) -> Option<&str> {
        self.contas
            .get(chave)
            .and_then(|conta| conta.apelido.as_deref())
    }

    /// Conta escolhida para a barra de tarefas no provedor, se houver escolha.
    pub fn conta_na_barra(&self, provedor: Provedor) -> Option<&str> {
        self.conta_na_barra
            .get(provedor.chave())
            .map(String::as_str)
    }

    /// Conta escolhida para o envio ao Loki no provedor, se houver escolha.
    pub fn conta_enviada(&self, provedor: Provedor) -> Option<&str> {
        self.conta_enviada.get(provedor.chave()).map(String::as_str)
    }

    /// A conta aparece no widget (se o provedor dela tambem estiver ligado la').
    pub fn mostra_no_widget(&self, chave: &str) -> bool {
        self.contas
            .get(chave)
            .and_then(|conta| conta.mostra_no_widget)
            .unwrap_or(true)
    }

    /// A conta aparece na barra de tarefas do Windows (se o provedor dela tambem
    /// estiver ligado la'). Suporta varias contas juntas no mesmo provedor; se
    /// ainda houver escolha legada de conta unica (`conta_na_barra`) sem nenhum
    /// `mostra_na_barra` gravado para o provedor, preserva aquela escolha.
    pub fn mostra_na_barra(
        &self,
        provedor: Provedor,
        chave: &str,
        chaves_do_provedor: &[&str],
    ) -> bool {
        let usa_multi = chaves_do_provedor.iter().any(|k| {
            self.contas
                .get(*k)
                .and_then(|conta| conta.mostra_na_barra)
                .is_some()
        });
        if !usa_multi {
            if let Some(legada) = self.conta_na_barra(provedor) {
                if chaves_do_provedor.contains(&legada) {
                    return legada == chave;
                }
            }
        }
        self.contas
            .get(chave)
            .and_then(|conta| conta.mostra_na_barra)
            .unwrap_or(true)
    }

    /// A sessao automatica esta' ligada nesta conta.
    pub fn sessao_auto(&self, chave: &str) -> bool {
        self.contas
            .get(chave)
            .and_then(|conta| conta.sessao_auto)
            .unwrap_or(false)
    }

    /// Ajustes gerais da sessao automatica do Codex (padrao: desligada).
    pub fn sessao_auto_codex(&self) -> crate::SessaoAutoConfig {
        self.sessao_auto_codex.clone().unwrap_or_default()
    }

    /// Ajustes do provedor Gemini (padrao: desligado).
    pub fn gemini(&self) -> GeminiConfig {
        self.gemini.clone().unwrap_or_default()
    }

    /// Preferencias de notificacao de resets bonus (normalizadas).
    pub fn notificacoes_resets(&self) -> NotificacoesResetsConfig {
        let mut cfg = self.notificacoes_resets.clone().unwrap_or_default();
        cfg.normalizar();
        cfg
    }

    /// Ajustes do historico de uso (normalizados).
    pub fn historico(&self) -> HistoricoConfig {
        let mut cfg = self.historico.clone().unwrap_or_default();
        cfg.normalizar();
        cfg
    }

    /// Estado de deduplicacao das notificacoes de resets bonus.
    pub fn resets_notif_estado(&self) -> ResetsNotifEstado {
        self.resets_notif_estado.clone().unwrap_or_default()
    }

    /// Envio dos tokens por conta e pasta ao Loki (padrao: desligado).
    pub fn envio_tokens_projeto(&self) -> bool {
        self.envio_tokens_projeto.unwrap_or(false)
    }

    /// Preferencias de monitores da barra de tarefas (normalizadas).
    pub fn barra_monitores(&self) -> BarraMonitoresConfig {
        let mut cfg = self.barra_monitores.clone().unwrap_or_default();
        cfg.normalizar();
        cfg
    }
}

pub fn ler_prefs(config_dir: &Path) -> Prefs {
    let _trava = trava();
    ler_prefs_sem_trava(config_dir)
}

fn ler_prefs_sem_trava(config_dir: &Path) -> Prefs {
    fs::read_to_string(config_dir.join(ARQUIVO_PREFS))
        .ok()
        .and_then(|conteudo| serde_json::from_str(&conteudo).ok())
        .unwrap_or_default()
}

fn gravar_prefs_sem_trava(config_dir: &Path, prefs: &Prefs) -> Result<(), String> {
    let conteudo = serde_json::to_string_pretty(prefs).map_err(|error| error.to_string())?;
    gravar_atomico(&config_dir.join(ARQUIVO_PREFS), &format!("{conteudo}\n"))
}

/// Define (ou limpa, com vazio/`None`) o apelido de uma conta. Acima de
/// `MAX_APELIDO` caracteres, o apelido e' cortado.
pub fn definir_apelido(
    config_dir: &Path,
    chave: &str,
    apelido: Option<String>,
) -> Result<(), String> {
    let _trava = trava();
    let apelido = apelido
        .map(|texto| {
            let cortado: String = texto.trim().chars().take(MAX_APELIDO).collect();
            cortado.trim_end().to_string()
        })
        .filter(|texto| !texto.is_empty());
    let mut prefs = ler_prefs_sem_trava(config_dir);
    match apelido {
        Some(apelido) => {
            prefs.contas.entry(chave.to_string()).or_default().apelido = Some(apelido);
        }
        None => {
            if let Some(conta) = prefs.contas.get_mut(chave) {
                conta.apelido = None;
                if *conta == PrefsConta::default() {
                    prefs.contas.remove(chave);
                }
            }
        }
    }
    gravar_prefs_sem_trava(config_dir, &prefs)
}

/// Mostra ou esconde uma conta no widget. Ligar volta ao padrao (o campo sai do
/// arquivo); so' o "desligado" fica gravado.
pub fn definir_mostra_no_widget(
    config_dir: &Path,
    chave: &str,
    mostra: bool,
) -> Result<(), String> {
    let _trava = trava();
    let mut prefs = ler_prefs_sem_trava(config_dir);
    let conta = prefs.contas.entry(chave.to_string()).or_default();
    conta.mostra_no_widget = (!mostra).then_some(false);
    if *conta == PrefsConta::default() {
        prefs.contas.remove(chave);
    }
    gravar_prefs_sem_trava(config_dir, &prefs)
}

/// Liga ou desliga a sessao automatica de uma conta. So' o "ligado" e' gravado.
pub fn definir_sessao_auto(config_dir: &Path, chave: &str, ligado: bool) -> Result<(), String> {
    let _trava = trava();
    let mut prefs = ler_prefs_sem_trava(config_dir);
    let conta = prefs.contas.entry(chave.to_string()).or_default();
    conta.sessao_auto = ligado.then_some(true);
    if *conta == PrefsConta::default() {
        prefs.contas.remove(chave);
    }
    gravar_prefs_sem_trava(config_dir, &prefs)
}

/// Grava os ajustes gerais da sessao automatica do Codex (ja' normalizados por
/// quem chama) e devolve o que ficou gravado. O `caminho_cli` recebido e'
/// ignorado: ele so' e' editado a' mao no `contas.json` (e' o que a mensagem de
/// "CLI nao encontrado" pede), e a tela aberta mandaria de volta um valor velho.
pub fn definir_sessao_auto_codex(
    config_dir: &Path,
    mut ajustes: crate::SessaoAutoConfig,
) -> Result<crate::SessaoAutoConfig, String> {
    let _trava = trava();
    let mut prefs = ler_prefs_sem_trava(config_dir);
    ajustes.caminho_cli = prefs.sessao_auto_codex().caminho_cli;
    prefs.sessao_auto_codex = Some(ajustes.clone());
    gravar_prefs_sem_trava(config_dir, &prefs)?;
    Ok(ajustes)
}

/// Grava os ajustes do provedor Gemini no `contas.json`, preservando `enviar_loki`
/// (gerenciado por `set_envio_provider`) e `caminho_cli` (editavel so' a' mao no
/// `contas.json`, mesmo padrao de Claude e Codex).
/// Devolve `(anterior, gravado)` de dentro da trava para quem chama detectar
/// mudancas de grupo ou de reabertura automatica.
pub fn definir_gemini(
    config_dir: &Path,
    mut ajustes: GeminiConfig,
) -> Result<(GeminiConfig, GeminiConfig), String> {
    let _trava = trava();
    let mut prefs = ler_prefs_sem_trava(config_dir);
    let anterior = prefs.gemini();
    ajustes.enviar_loki = anterior.enviar_loki;
    ajustes.caminho_cli = anterior.caminho_cli.clone();
    ajustes.grupo = crate::gemini_usage::normalize_grupo(&ajustes.grupo);
    ajustes.sessao_auto.caminho_cli.clear();
    crate::normalize_sessao_auto(&mut ajustes.sessao_auto);
    prefs.gemini = Some(ajustes.clone());
    gravar_prefs_sem_trava(config_dir, &prefs)?;
    Ok((anterior, ajustes))
}

/// Liga ou desliga o envio ao Loki do provedor Gemini no `contas.json`.
pub fn definir_gemini_envio(config_dir: &Path, enviar: bool) -> Result<(), String> {
    let _trava = trava();
    let mut prefs = ler_prefs_sem_trava(config_dir);
    let mut gemini = prefs.gemini();
    gemini.enviar_loki = enviar;
    prefs.gemini = Some(gemini);
    gravar_prefs_sem_trava(config_dir, &prefs)
}

/// Liga ou desliga o envio dos tokens por conta e pasta ao Loki.
pub fn definir_envio_tokens_projeto(config_dir: &Path, enviar: bool) -> Result<(), String> {
    let _trava = trava();
    let mut prefs = ler_prefs_sem_trava(config_dir);
    prefs.envio_tokens_projeto = enviar.then_some(true);
    gravar_prefs_sem_trava(config_dir, &prefs)
}

/// Grava os ajustes do historico de uso em `contas.json`.
pub fn definir_historico(
    config_dir: &Path,
    mut ajustes: HistoricoConfig,
) -> Result<HistoricoConfig, String> {
    let _trava = trava();
    let mut prefs = ler_prefs_sem_trava(config_dir);
    ajustes.normalizar();
    prefs.historico = Some(ajustes.clone());
    gravar_prefs_sem_trava(config_dir, &prefs)?;
    Ok(ajustes)
}

/// Grava as preferencias de notificacao de resets bonus em `contas.json`.
pub fn definir_notificacoes_resets(
    config_dir: &Path,
    mut ajustes: NotificacoesResetsConfig,
) -> Result<NotificacoesResetsConfig, String> {
    let _trava = trava();
    let mut prefs = ler_prefs_sem_trava(config_dir);
    ajustes.normalizar();
    prefs.notificacoes_resets = Some(ajustes.clone());
    gravar_prefs_sem_trava(config_dir, &prefs)?;
    Ok(ajustes)
}

/// Grava as preferencias de monitores da barra de tarefas em `contas.json`.
pub fn definir_barra_monitores(
    config_dir: &Path,
    mut ajustes: BarraMonitoresConfig,
) -> Result<BarraMonitoresConfig, String> {
    let _trava = trava();
    let mut prefs = ler_prefs_sem_trava(config_dir);
    ajustes.normalizar();
    prefs.barra_monitores = Some(ajustes.clone());
    gravar_prefs_sem_trava(config_dir, &prefs)?;
    Ok(ajustes)
}

/// Atualiza o estado de deduplicacao das notificacoes de resets bonus dentro da
/// trava de `contas.json`, passando tambem as `Prefs` recem-lidas sob a trava
/// para evitar preferencias/apelidos defasados. So' regrava o arquivo se o
/// estado realmente mudou.
pub fn atualizar_resets_notif_estado<F, R>(config_dir: &Path, f: F) -> Result<R, String>
where
    F: FnOnce(&Prefs, &mut ResetsNotifEstado) -> R,
{
    let _trava = trava();
    let mut prefs = ler_prefs_sem_trava(config_dir);
    let anterior = prefs.resets_notif_estado();
    let mut atual = anterior.clone();
    let retorno = f(&prefs, &mut atual);
    if atual != anterior {
        prefs.resets_notif_estado = Some(atual);
        gravar_prefs_sem_trava(config_dir, &prefs)?;
    }
    Ok(retorno)
}

/// Grava a conta escolhida (barra ou envio) no mapa por provedor que `mapa` aponta.
fn definir_escolha(
    config_dir: &Path,
    chave: &str,
    mapa: fn(&mut Prefs) -> &mut BTreeMap<String, String>,
) -> Result<(), String> {
    let provedor =
        Provedor::da_chave(chave).ok_or_else(|| format!("Conta desconhecida: {chave}"))?;
    let _trava = trava();
    let mut prefs = ler_prefs_sem_trava(config_dir);
    mapa(&mut prefs).insert(provedor.chave().to_string(), chave.to_string());
    gravar_prefs_sem_trava(config_dir, &prefs)
}

/// Escolhe a conta que a barra de tarefas mostra no provedor dela (modo legado
/// de conta unica).
pub fn definir_conta_na_barra(config_dir: &Path, chave: &str) -> Result<(), String> {
    definir_escolha(config_dir, chave, |prefs| &mut prefs.conta_na_barra)
}

/// Liga ou desliga uma conta na barra de tarefas do Windows (permite exibir
/// varias contas do mesmo provedor lado a lado). Se havia escolha legada em
/// `conta_na_barra` para o provedor, migra o estado das demais contas antes de
/// remover o campo legado.
pub fn definir_mostra_na_barra(config_dir: &Path, chave: &str, mostra: bool) -> Result<(), String> {
    let _trava = trava();
    let mut prefs = ler_prefs_sem_trava(config_dir);
    if let Some(provedor) = Provedor::da_chave(chave) {
        if let Some(legada) = prefs.conta_na_barra.remove(provedor.chave()) {
            let contas = listar_sem_trava(config_dir, provedor);
            if contas.iter().any(|c| c.chave == legada) {
                for outra in &contas {
                    if outra.chave != chave && outra.chave != legada {
                        let entry = prefs.contas.entry(outra.chave.clone()).or_default();
                        if entry.mostra_na_barra.is_none() {
                            entry.mostra_na_barra = Some(false);
                        }
                    }
                }
            }
        }
    }
    let conta = prefs.contas.entry(chave.to_string()).or_default();
    conta.mostra_na_barra = (!mostra).then_some(false);
    if *conta == PrefsConta::default() {
        prefs.contas.remove(chave);
    }
    gravar_prefs_sem_trava(config_dir, &prefs)
}

/// Escolhe a conta enviada ao Loki no provedor dela.
pub fn definir_conta_enviada(config_dir: &Path, chave: &str) -> Result<(), String> {
    definir_escolha(config_dir, chave, |prefs| &mut prefs.conta_enviada)
}

/// Grava a nova ordem dos cards. Chaves que nao estao na tela agora (ex.: de um
/// provedor desativado) mantem-se no fim, para nao perderem a posicao salva.
pub fn definir_ordem(config_dir: &Path, nova: &[String]) -> Result<(), String> {
    let _trava = trava();
    let mut prefs = ler_prefs_sem_trava(config_dir);
    let mut ordem: Vec<String> = Vec::new();
    for chave in nova.iter().chain(prefs.ordem.iter()) {
        if !ordem.contains(chave) {
            ordem.push(chave.clone());
        }
    }
    prefs.ordem = ordem;
    gravar_prefs_sem_trava(config_dir, &prefs)
}

/// Aplica a ordem salva as chaves presentes (que ja' chegam na ordem natural:
/// provedores na ordem do `config.json`, principal primeiro). As que estao na ordem
/// salva vem na ordem dela; uma chave nova entra logo depois da ultima do mesmo
/// provedor, ou no fim se o provedor ainda nao aparece.
pub fn ordenar(presentes: &[String], salva: &[String]) -> Vec<String> {
    let mut saida: Vec<String> = Vec::new();
    for chave in salva {
        if presentes.contains(chave) && !saida.contains(chave) {
            saida.push(chave.clone());
        }
    }
    for chave in presentes {
        if saida.contains(chave) {
            continue;
        }
        let provedor = chave.split(':').next().unwrap_or(chave);
        let posicao = saida
            .iter()
            .rposition(|outra| outra.split(':').next() == Some(provedor))
            .map(|indice| indice + 1)
            .unwrap_or(saida.len());
        saida.insert(posicao, chave.clone());
    }
    saida
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Pasta temporaria exclusiva de cada teste (os testes rodam em paralelo).
    fn pasta(nome: &str) -> PathBuf {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "ai-usage-contas-{nome}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn claude(caminho: &Path, org: &str, email: &str) {
        claude_auth::store(caminho, "sk-teste", org, Some(email.to_string())).unwrap();
    }

    fn codex(caminho: &Path, account_id: &str, email: &str) {
        let conteudo = serde_json::json!({
            "tokens": { "access_token": "tok", "account_id": account_id },
            "email": email,
        });
        gravar_atomico(caminho, &conteudo.to_string()).unwrap();
    }

    fn chave_claude(org: &str, email: &str) -> String {
        chave_da_identidade(
            Provedor::Claude,
            &claude_auth::identity_of(org, Some(email)),
        )
    }

    #[test]
    fn so_o_arquivo_legado_e_a_principal_como_hoje() {
        let dir = pasta("legado");
        claude(&claude_auth::auth_file(&dir), "org-a", "a@x.com");
        let contas = listar(&dir, Provedor::Claude);
        assert_eq!(contas.len(), 1);
        assert!(contas[0].principal);
        assert_eq!(contas[0].chave, chave_claude("org-a", "a@x.com"));
        assert_eq!(contas[0].email.as_deref(), Some("a@x.com"));
        assert!(listar(&dir, Provedor::Codex).is_empty());
    }

    #[test]
    fn login_novo_vai_para_o_legado_e_depois_para_contas() {
        let dir = pasta("destino");
        let id_a = claude_auth::identity_of("org-a", Some("a@x.com"));
        let (arquivo, chave_a) = destino_do_login(&dir, Provedor::Claude, &id_a).unwrap();
        assert_eq!(arquivo, claude_auth::auth_file(&dir));
        claude(&arquivo, "org-a", "a@x.com");

        let id_b = claude_auth::identity_of("org-b", Some("b@x.com"));
        let (arquivo_b, chave_b) = destino_do_login(&dir, Provedor::Claude, &id_b).unwrap();
        assert_ne!(arquivo_b, claude_auth::auth_file(&dir));
        claude(&arquivo_b, "org-b", "b@x.com");

        let contas = listar(&dir, Provedor::Claude);
        let chaves: Vec<&str> = contas.iter().map(|c| c.chave.as_str()).collect();
        assert_eq!(chaves, vec![chave_a.as_str(), chave_b.as_str()]);
        assert!(contas[0].principal && !contas[1].principal);
    }

    #[test]
    fn terceira_conta_e_recusada_mas_reconectar_continua_valendo() {
        let dir = pasta("limite");
        for (org, email) in [("org-a", "a@x.com"), ("org-b", "b@x.com")] {
            let identidade = claude_auth::identity_of(org, Some(email));
            let (arquivo, _) = destino_do_login(&dir, Provedor::Claude, &identidade).unwrap();
            claude(&arquivo, org, email);
        }
        let id_c = claude_auth::identity_of("org-c", Some("c@x.com"));
        let erro = destino_do_login(&dir, Provedor::Claude, &id_c).unwrap_err();
        assert!(erro.contains("até 2 contas"), "mensagem: {erro}");
        // Reconectar uma das duas nao esbarra no limite.
        let id_b = claude_auth::identity_of("org-b", Some("b@x.com"));
        assert!(destino_do_login(&dir, Provedor::Claude, &id_b).is_ok());
        // O limite e' por provedor: o Codex continua livre.
        assert!(destino_do_login(&dir, Provedor::Codex, "acc|c@x.com").is_ok());
        assert_eq!(listar(&dir, Provedor::Claude).len(), 2);
    }

    #[test]
    fn reconectar_a_mesma_conta_nao_duplica() {
        let dir = pasta("dedupe");
        claude(&claude_auth::auth_file(&dir), "org-a", "a@x.com");
        let id_b = claude_auth::identity_of("org-b", Some("b@x.com"));
        let (arquivo_b, _) = destino_do_login(&dir, Provedor::Claude, &id_b).unwrap();
        claude(&arquivo_b, "org-b", "b@x.com");

        // E-mail com caixa diferente continua sendo a mesma conta.
        let id_b_de_novo = claude_auth::identity_of("org-b", Some("B@X.com"));
        let (destino, _) = destino_do_login(&dir, Provedor::Claude, &id_b_de_novo).unwrap();
        assert_eq!(destino, arquivo_b);
        let id_a = claude_auth::identity_of("org-a", Some("a@x.com"));
        let (destino, _) = destino_do_login(&dir, Provedor::Claude, &id_a).unwrap();
        assert_eq!(destino, claude_auth::auth_file(&dir));
        assert_eq!(listar(&dir, Provedor::Claude).len(), 2);
    }

    #[test]
    fn tornar_principal_troca_os_arquivos_sem_mudar_as_chaves() {
        let dir = pasta("promover");
        codex(&codex_auth::auth_file(&dir), "acc-a", "a@x.com");
        let id_b = "acc-b|b@x.com";
        let (arquivo_b, chave_b) = destino_do_login(&dir, Provedor::Codex, id_b).unwrap();
        codex(&arquivo_b, "acc-b", "b@x.com");
        let chave_a = listar(&dir, Provedor::Codex)[0].chave.clone();

        tornar_principal(&dir, &chave_b).unwrap();
        let contas = listar(&dir, Provedor::Codex);
        assert_eq!(contas.len(), 2);
        assert_eq!(contas[0].chave, chave_b);
        assert!(contas[0].principal);
        assert_eq!(contas[0].arquivo, codex_auth::auth_file(&dir));
        assert_eq!(contas[1].chave, chave_a);

        // A versao antiga le' o arquivo legado: agora ele tem a conta B.
        let (_, email) = codex_auth::identity(&codex_auth::auth_file(&dir)).unwrap();
        assert_eq!(email.as_deref(), Some("b@x.com"));
    }

    #[test]
    fn sem_legado_a_primeira_extra_vira_principal() {
        let dir = pasta("sem-legado");
        claude(&claude_auth::auth_file(&dir), "org-a", "a@x.com");
        let id_b = claude_auth::identity_of("org-b", Some("b@x.com"));
        let (arquivo_b, chave_b) = destino_do_login(&dir, Provedor::Claude, &id_b).unwrap();
        claude(&arquivo_b, "org-b", "b@x.com");

        // A versao antiga clicou em "Desconectar": apagou so' o legado.
        fs::remove_file(claude_auth::auth_file(&dir)).unwrap();
        let contas = listar(&dir, Provedor::Claude);
        assert_eq!(contas.len(), 1);
        assert_eq!(contas[0].chave, chave_b);
        assert!(contas[0].principal);
        assert!(claude_auth::auth_file(&dir).exists());
        assert!(!arquivo_b.exists());
    }

    #[test]
    fn legado_ilegivel_nao_e_sobrescrito() {
        let dir = pasta("ilegivel");
        let id_b = claude_auth::identity_of("org-b", Some("b@x.com"));
        let arquivo_b = dir.join("contas").join("claude").join(format!(
            "{}.json",
            sufixo(&chave_da_identidade(Provedor::Claude, &id_b))
        ));
        claude(&arquivo_b, "org-b", "b@x.com");
        // Legado presente mas pela metade (gravacao em curso).
        fs::write(claude_auth::auth_file(&dir), "{\"session_k").unwrap();

        let contas = listar(&dir, Provedor::Claude);
        assert_eq!(contas.len(), 1);
        assert!(!contas[0].principal);
        assert!(arquivo_b.exists());
        assert_eq!(
            fs::read_to_string(claude_auth::auth_file(&dir)).unwrap(),
            "{\"session_k"
        );
    }

    #[test]
    fn versao_antiga_reconectou_em_uma_extra() {
        let dir = pasta("reconectou");
        claude(&claude_auth::auth_file(&dir), "org-a", "a@x.com");
        let id_b = claude_auth::identity_of("org-b", Some("b@x.com"));
        let (arquivo_b, chave_b) = destino_do_login(&dir, Provedor::Claude, &id_b).unwrap();
        claude(&arquivo_b, "org-b", "b@x.com");

        // A versao antiga reconecta com a conta B: sobrescreve o legado.
        claude(&claude_auth::auth_file(&dir), "org-b", "b@x.com");
        let contas = listar(&dir, Provedor::Claude);
        assert_eq!(contas.len(), 1);
        assert_eq!(contas[0].chave, chave_b);
        assert!(contas[0].principal);
        assert!(!arquivo_b.exists());
    }

    #[test]
    fn remover_a_principal_promove_a_proxima_e_limpa_as_prefs() {
        let dir = pasta("remover");
        claude(&claude_auth::auth_file(&dir), "org-a", "a@x.com");
        let id_b = claude_auth::identity_of("org-b", Some("b@x.com"));
        let (arquivo_b, chave_b) = destino_do_login(&dir, Provedor::Claude, &id_b).unwrap();
        claude(&arquivo_b, "org-b", "b@x.com");
        let chave_a = chave_claude("org-a", "a@x.com");
        definir_apelido(&dir, &chave_a, Some("Pessoal".to_string())).unwrap();
        definir_ordem(&dir, &[chave_b.clone(), chave_a.clone()]).unwrap();
        definir_conta_na_barra(&dir, &chave_a).unwrap();
        definir_conta_enviada(&dir, &chave_a).unwrap();
        let antes = ler_prefs(&dir);
        assert_eq!(
            antes.conta_na_barra(Provedor::Claude),
            Some(chave_a.as_str())
        );
        assert_eq!(
            antes.conta_enviada(Provedor::Claude),
            Some(chave_a.as_str())
        );

        remover(&dir, &chave_a).unwrap();
        let contas = listar(&dir, Provedor::Claude);
        assert_eq!(contas.len(), 1);
        assert_eq!(contas[0].chave, chave_b);
        assert!(contas[0].principal);
        let prefs = ler_prefs(&dir);
        assert_eq!(prefs.apelido(&chave_a), None);
        // A barra e o envio voltam a' principal (a escolha some com a conta).
        assert_eq!(prefs.conta_na_barra(Provedor::Claude), None);
        assert_eq!(prefs.conta_enviada(Provedor::Claude), None);
        assert_eq!(prefs.ordem, vec![chave_b]);
    }

    #[test]
    fn apelido_vazio_limpa() {
        let dir = pasta("apelido");
        definir_apelido(&dir, "claude:1", Some("  Trabalho ".to_string())).unwrap();
        assert_eq!(ler_prefs(&dir).apelido("claude:1"), Some("Trabalho"));
        definir_apelido(&dir, "claude:1", Some("   ".to_string())).unwrap();
        assert_eq!(ler_prefs(&dir), Prefs::default());
    }

    #[test]
    fn mostra_no_widget_so_grava_o_desligado() {
        let dir = pasta("widget");
        assert!(ler_prefs(&dir).mostra_no_widget("claude:1"));
        definir_mostra_no_widget(&dir, "claude:1", false).unwrap();
        assert!(!ler_prefs(&dir).mostra_no_widget("claude:1"));
        // Ligar de novo tira o campo, e a conta sem mais nada sai do arquivo.
        definir_mostra_no_widget(&dir, "claude:1", true).unwrap();
        assert_eq!(ler_prefs(&dir), Prefs::default());
        // O apelido nao se perde ao mexer no widget, nem o widget ao limpar o apelido.
        definir_apelido(&dir, "claude:1", Some("Trabalho".to_string())).unwrap();
        definir_mostra_no_widget(&dir, "claude:1", false).unwrap();
        definir_apelido(&dir, "claude:1", None).unwrap();
        let prefs = ler_prefs(&dir);
        assert!(!prefs.mostra_no_widget("claude:1"));
        assert_eq!(prefs.apelido("claude:1"), None);
    }

    #[test]
    fn apelido_longo_e_cortado_no_limite() {
        let dir = pasta("apelido-longo");
        definir_apelido(
            &dir,
            "claude:1",
            Some("Conta do trabalho da empresa".to_string()),
        )
        .unwrap();
        assert_eq!(
            ler_prefs(&dir).apelido("claude:1"),
            Some("Conta do trabalho da")
        );
        // O corte que termina num espaco nao deixa o espaco no fim.
        definir_apelido(
            &dir,
            "claude:1",
            Some("Conta do trabalho   xyz".to_string()),
        )
        .unwrap();
        assert_eq!(
            ler_prefs(&dir).apelido("claude:1"),
            Some("Conta do trabalho")
        );
        // Conta caracteres, nao bytes: acentos nao encurtam o limite.
        definir_apelido(&dir, "claude:1", Some("ç".repeat(25))).unwrap();
        assert_eq!(
            ler_prefs(&dir).apelido("claude:1"),
            Some("ç".repeat(MAX_APELIDO).as_str())
        );
    }

    #[test]
    fn ordenar_respeita_a_salva_e_poe_a_nova_junto_do_provedor() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        // Sem ordem salva: a natural.
        assert_eq!(
            ordenar(&s(&["claude:a", "codex:x"]), &[]),
            s(&["claude:a", "codex:x"])
        );
        // Ordem salva manda; a conta nova do Claude entra depois da outra do Claude.
        assert_eq!(
            ordenar(
                &s(&["claude:a", "claude:b", "codex:x"]),
                &s(&["codex:x", "claude:a"])
            ),
            s(&["codex:x", "claude:a", "claude:b"])
        );
        // Chave salva que nao esta' presente e' ignorada; o placeholder do provedor
        // sem conta ("codex") tambem e' uma chave como outra qualquer.
        assert_eq!(
            ordenar(
                &s(&["codex", "claude:a"]),
                &s(&["claude:z", "codex", "claude:a"])
            ),
            s(&["codex", "claude:a"])
        );
    }

    #[test]
    fn definir_ordem_preserva_quem_nao_esta_na_tela() {
        let dir = pasta("ordem");
        definir_ordem(&dir, &["claude:a".to_string(), "codex:x".to_string()]).unwrap();
        // Codex desativado: a tela so' mostra o Claude.
        definir_ordem(&dir, &["claude:b".to_string(), "claude:a".to_string()]).unwrap();
        assert_eq!(
            ler_prefs(&dir).ordem,
            vec!["claude:b", "claude:a", "codex:x"]
        );
    }

    #[test]
    fn definir_gemini_preserva_enviar_loki_e_normaliza_grupo() {
        let dir = pasta("gemini");
        definir_gemini_envio(&dir, true).unwrap();
        let mut prefs = ler_prefs(&dir);
        prefs.gemini.as_mut().unwrap().caminho_cli = "C:\\agy\\agy.exe".to_string();
        gravar_prefs_sem_trava(&dir, &prefs).unwrap();

        let (anterior, gravado) = definir_gemini(
            &dir,
            GeminiConfig {
                habilitado: true,
                mostra_na_taskbar_windows: true,
                mostra_no_widget: true,
                enviar_loki: false,
                grupo: "3p".to_string(),
                caminho_cli: String::new(),
                sessao_auto: crate::SessaoAutoConfig::default(),
            },
        )
        .unwrap();
        assert_eq!(anterior.grupo, "gemini");
        assert!(gravado.enviar_loki);
        assert_eq!(gravado.grupo, "terceiros");
        assert_eq!(gravado.caminho_cli, "C:\\agy\\agy.exe");
        let lido = ler_prefs(&dir).gemini();
        assert_eq!(lido, gravado);

        // Desligar o envio ao Loki preserva os demais ajustes do Gemini.
        definir_gemini_envio(&dir, false).unwrap();
        let apos_desligar = ler_prefs(&dir).gemini();
        assert!(!apos_desligar.enviar_loki);
        assert_eq!(apos_desligar.grupo, "terceiros");
        assert_eq!(apos_desligar.caminho_cli, "C:\\agy\\agy.exe");

        // Retrocompatibilidade: contas.json da 0.2.75 sem `enviarLoki` desserializa como false.
        let dir_legado = pasta("gemini-legado");
        fs::write(
            dir_legado.join(ARQUIVO_PREFS),
            r#"{"gemini":{"habilitado":true,"grupo":"maior"}}"#,
        )
        .unwrap();
        let legado = ler_prefs(&dir_legado).gemini();
        assert!(legado.habilitado);
        assert_eq!(legado.grupo, "maior");
        assert!(!legado.enviar_loki);
    }

    #[test]
    fn barra_monitores_normaliza_e_persiste() {
        let dir = pasta("barra-monitores");
        let padrao = ler_prefs(&dir).barra_monitores();
        assert_eq!(padrao.modo, "principal");
        assert!(padrao.selecionados.is_empty());

        let gravado = definir_barra_monitores(
            &dir,
            BarraMonitoresConfig {
                modo: " SELECIONADOS ".to_string(),
                selecionados: vec![
                    " \\\\.\\DISPLAY1 ".to_string(),
                    "".to_string(),
                    "\\\\.\\display1".to_string(),
                    "\\\\.\\DISPLAY2".to_string(),
                ],
            },
        )
        .unwrap();
        assert_eq!(gravado.modo, "selecionados");
        assert_eq!(
            gravado.selecionados,
            vec!["\\\\.\\DISPLAY1".to_string(), "\\\\.\\DISPLAY2".to_string()]
        );
        assert_eq!(ler_prefs(&dir).barra_monitores(), gravado);

        let invalido = definir_barra_monitores(
            &dir,
            BarraMonitoresConfig {
                modo: "qualquer-coisa".to_string(),
                selecionados: Vec::new(),
            },
        )
        .unwrap();
        assert_eq!(invalido.modo, "principal");
    }

    #[test]
    fn mostra_na_barra_permite_varias_contas_e_migra_legado() {
        let dir = pasta("barra-multi-contas");
        let chaves = ["claude:a", "claude:b"];

        // Padrao: ambas as contas aparecem na barra.
        let inicial = ler_prefs(&dir);
        assert!(inicial.mostra_na_barra(Provedor::Claude, "claude:a", &chaves));
        assert!(inicial.mostra_na_barra(Provedor::Claude, "claude:b", &chaves));

        // Desligar uma conta mantem a outra ligada.
        definir_mostra_na_barra(&dir, "claude:b", false).unwrap();
        let prefs = ler_prefs(&dir);
        assert!(prefs.mostra_na_barra(Provedor::Claude, "claude:a", &chaves));
        assert!(!prefs.mostra_na_barra(Provedor::Claude, "claude:b", &chaves));

        // Religa a segunda: ambas aparecem de novo e o registro vazio sai do arquivo.
        definir_mostra_na_barra(&dir, "claude:b", true).unwrap();
        assert_eq!(ler_prefs(&dir), Prefs::default());

        // Retrocompatibilidade: escolha legada em `conta_na_barra` mostra so' a escolhida.
        definir_conta_na_barra(&dir, "claude:b").unwrap();
        let legado = ler_prefs(&dir);
        assert!(!legado.mostra_na_barra(Provedor::Claude, "claude:a", &chaves));
        assert!(legado.mostra_na_barra(Provedor::Claude, "claude:b", &chaves));

        // Ligar a outra conta via novo comando remove o legado e exibe ambas.
        definir_mostra_na_barra(&dir, "claude:a", true).unwrap();
        let migrado = ler_prefs(&dir);
        assert_eq!(migrado.conta_na_barra(Provedor::Claude), None);
        assert!(migrado.mostra_na_barra(Provedor::Claude, "claude:a", &chaves));
        assert!(migrado.mostra_na_barra(Provedor::Claude, "claude:b", &chaves));
    }
}
