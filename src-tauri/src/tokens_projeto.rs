// Tokens gastos por provedor + conta + projeto (pasta), para o envio ao Loki.
//
// A metrica de cota (percentual 5h/7d) vem das APIs dos provedores e e' so' da
// conta inteira. O gasto por pasta so' existe nos transcripts locais, que estes
// tres CLIs gravam com o diretorio de trabalho e a conta da sessao:
//
//   Claude: ~/.claude/projects/**/*.jsonl (e de cada perfil: ~/.claude-*/projects e
//           $CLAUDE_CONFIG_DIR/projects)
//           `cwd` em cada linha; a conta vem das linhas `session-owner`
//           (`organizationUuid`, a mesma org que o app guarda no login); os tokens
//           em `message.usage` das linhas `assistant`. Uma mensagem com varios
//           blocos vira varias linhas seguidas com o mesmo `message.id` e o mesmo
//           `usage`: conta so' a primeira. Subagentes (`<sessao>/subagents/*.jsonl`)
//           nao tem `session-owner`; herdam a conta do transcript da sessao.
//   Codex:  ~/.codex/sessions/AAAA/MM/DD/rollout-*.jsonl
//           `session_meta` traz `cwd` e `creator_account_id` (o mesmo `account_id`
//           do login); `turn_context` traz `cwd` e `model`; os eventos
//           `token_count` trazem o total ACUMULADO da sessao, entao o gasto e' a
//           diferenca para o total anterior.
//   Gemini: ~/.gemini/antigravity-cli/brain/<conversa>/.system_generated/logs/transcript.jsonl
//           linhas com `input_tokens`/`output_tokens`/`cache_read_tokens`; a pasta
//           vem do `history.jsonl` (campo `workspace` por `conversationId`). O app
//           so' tem uma conta Gemini.
//
// O projeto e' a pasta onde a sessao comecou (o primeiro `cwd`): entrar numa
// subpasta no meio da sessao (`cd src-tauri`) nao cria um projeto novo.
//
// Leitura incremental: o estado (`tokens-projeto.json` no config_dir) guarda, por
// arquivo, ate' onde ja' foi lido e o contexto (conta, pasta, modelo, ultimo total
// do Codex). Cada leitura so' soma o que entrou depois disso. O estado so' e'
// gravado (`confirmar`) depois que o envio deu certo; se o Loki falhar, a proxima
// leitura soma de novo o mesmo trecho. Na primeira leitura (sem estado) nada e'
// somado: os arquivos que ja' existem entram com o tamanho atual, entao so' vai o
// consumo dali em diante, sem o historico.
//
// Arquivo novo (ou que encolheu) e' lido do inicio, mas so' contam as linhas com
// horario depois da leitura anterior (com folga). Isso descarta as linhas que uma
// sessao retomada copia para o arquivo novo, que ja' foram contadas no original.

use std::{
    collections::{BTreeMap, HashMap},
    fs,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::contas::{gravar_atomico, Provedor};

const ARQUIVO_ESTADO: &str = "tokens-projeto.json";

/// Folga do corte por horario em arquivos novos: uma linha gravada pouco antes da
/// leitura anterior, mas num arquivo que ela ainda nao viu, continua contando.
const FOLGA_SEGUNDOS: i64 = 30;

pub const CONTA_DESCONHECIDA: &str = "desconhecida";
pub const PROJETO_DESCONHECIDO: &str = "desconhecido";
pub const MODELO_DESCONHECIDO: &str = "desconhecido";

/// Marcador de conta das linhas do Gemini: o transcript nao diz a conta, e o app
/// so' tem uma.
const CONTA_GEMINI: &str = "gemini";

/// Tokens de um trecho. `entrada` nao inclui o cache (no Codex, cujo
/// `input_tokens` inclui o cache, ele e' descontado), para os quatro somarem o total.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Tokens {
    pub entrada: u64,
    pub saida: u64,
    pub cache_leitura: u64,
    pub cache_escrita: u64,
}

impl Tokens {
    pub fn total(&self) -> u64 {
        self.entrada + self.saida + self.cache_leitura + self.cache_escrita
    }

    fn vazio(&self) -> bool {
        self.total() == 0
    }

    fn somar(&mut self, outro: &Tokens) {
        self.entrada += outro.entrada;
        self.saida += outro.saida;
        self.cache_leitura += outro.cache_leitura;
        self.cache_escrita += outro.cache_escrita;
    }

    fn menos(&self, anterior: &Tokens) -> Tokens {
        Tokens {
            entrada: self.entrada.saturating_sub(anterior.entrada),
            saida: self.saida.saturating_sub(anterior.saida),
            cache_leitura: self.cache_leitura.saturating_sub(anterior.cache_leitura),
            cache_escrita: self.cache_escrita.saturating_sub(anterior.cache_escrita),
        }
    }
}

/// Agrupamento do envio: uma linha no Loki por chave.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Chave {
    pub provedor: Provedor,
    pub conta: String,
    pub projeto: String,
    pub modelo: String,
}

/// Rotulo (apelido, senao e-mail) das contas conectadas no app, pelo identificador
/// que aparece nos transcripts. Uma sessao de conta que nao esta' conectada no app
/// vai como `CONTA_DESCONHECIDA`.
#[derive(Debug, Clone, Default)]
pub struct Contas {
    /// `organizationUuid` -> rotulo.
    pub claude: HashMap<String, String>,
    /// `account_id` do ChatGPT -> rotulo.
    pub codex: HashMap<String, String>,
    /// Rotulo da conta do Gemini.
    pub gemini: String,
}

impl Contas {
    fn rotulo(&self, provedor: Provedor, id: Option<&str>) -> String {
        let achado = match provedor {
            Provedor::Claude => id.and_then(|id| self.claude.get(id)).cloned(),
            Provedor::Codex => id.and_then(|id| self.codex.get(id)).cloned(),
            Provedor::Gemini => Some(self.gemini.clone()).filter(|r| !r.is_empty()),
        };
        achado.unwrap_or_else(|| CONTA_DESCONHECIDA.to_string())
    }
}

/// Onde estao os transcripts. `None` = provedor sem pasta (nao e' lido).
#[derive(Debug, Clone, Default)]
pub struct Fontes {
    /// `projects` de cada pasta de configuracao do Claude Code.
    pub claude: Vec<PathBuf>,
    /// `~/.codex/sessions`
    pub codex: Option<PathBuf>,
    /// `~/.gemini/antigravity-cli` (le' `brain/` e `history.jsonl`)
    pub gemini: Option<PathBuf>,
}

impl Fontes {
    pub fn padrao() -> Self {
        let home = dirs::home_dir();
        Self {
            claude: pastas_claude(home.as_deref()),
            codex: home.as_ref().map(|h| h.join(".codex").join("sessions")),
            gemini: home
                .as_ref()
                .map(|h| h.join(".gemini").join("antigravity-cli")),
        }
    }
}

/// `projects` de cada pasta de configuracao do Claude Code: a padrao
/// (`~/.claude`), os perfis lado a lado (`~/.claude-<nome>`, usados com
/// `CLAUDE_CONFIG_DIR`) e a do `CLAUDE_CONFIG_DIR` do proprio app, se houver. O
/// app roda pelo tray, entao nao herda o `CLAUDE_CONFIG_DIR` de um terminal: por
/// isso os perfis sao procurados pelo nome.
pub(crate) fn pastas_claude(home: Option<&Path>) -> Vec<PathBuf> {
    let mut pastas: Vec<PathBuf> = Vec::new();
    if let Some(home) = home {
        if let Ok(entradas) = fs::read_dir(home) {
            for entrada in entradas.flatten() {
                let nome = entrada.file_name().to_string_lossy().to_string();
                if nome == ".claude" || nome.starts_with(".claude-") {
                    pastas.push(entrada.path().join("projects"));
                }
            }
        }
    }
    if let Some(dir) = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|d| !d.is_empty()) {
        pastas.push(PathBuf::from(dir).join("projects"));
    }
    pastas.retain(|p| p.is_dir());
    // Sem repetir a mesma pasta (CLAUDE_CONFIG_DIR apontando para um perfil ja' achado).
    pastas.sort_by_key(|p| p.to_string_lossy().to_lowercase());
    pastas.dedup_by_key(|p| p.to_string_lossy().to_lowercase());
    pastas
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Estado {
    /// Momento da leitura anterior (RFC 3339). `None` = ainda nao houve leitura.
    ultima_leitura: Option<String>,
    arquivos: BTreeMap<String, EstadoArquivo>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct EstadoArquivo {
    /// Bytes ja' lidos (sempre no fim de uma linha completa).
    offset: u64,
    /// Contexto ate' `offset`. `None` = o arquivo entrou na linha de base e nunca
    /// foi lido: na primeira vez que crescer, e' relido do inicio so' para montar o
    /// contexto, somando apenas o que veio depois de `offset`.
    #[serde(skip_serializing_if = "Option::is_none")]
    ctx: Option<Contexto>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Contexto {
    /// Identificador da conta no transcript (org no Claude, account_id no Codex).
    #[serde(skip_serializing_if = "Option::is_none")]
    conta: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cwd: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    modelo: Option<String>,
    /// Claude: `message.id` da ultima linha `assistant` (deduplicacao).
    #[serde(skip_serializing_if = "Option::is_none")]
    ultimo_id: Option<String>,
    /// Codex: ultimo total acumulado visto.
    #[serde(skip_serializing_if = "Option::is_none")]
    total: Option<Tokens>,
}

/// Resultado de uma leitura: o gasto agrupado e o estado a gravar se o envio der
/// certo.
#[derive(Debug)]
pub struct Leitura {
    estado: Estado,
    pub agregado: BTreeMap<Chave, Tokens>,
}

fn caminho_estado(config_dir: &Path) -> PathBuf {
    config_dir.join(ARQUIVO_ESTADO)
}

fn ler_estado(config_dir: &Path) -> Estado {
    fs::read_to_string(caminho_estado(config_dir))
        .ok()
        .and_then(|conteudo| serde_json::from_str(&conteudo).ok())
        .unwrap_or_default()
}

/// Grava o estado da leitura (o trecho lido nao sera' somado de novo).
pub fn confirmar(config_dir: &Path, leitura: &Leitura) -> Result<(), String> {
    let conteudo = serde_json::to_string(&leitura.estado).map_err(|error| error.to_string())?;
    gravar_atomico(&caminho_estado(config_dir), &conteudo)
}

/// Apaga o estado: ao religar o envio, volta a valer so' o consumo dali em diante.
pub fn esquecer(config_dir: &Path) {
    let caminho = caminho_estado(config_dir);
    if caminho.exists() {
        let _ = fs::remove_file(caminho);
    }
}

fn parse_ts(valor: Option<&Value>) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(valor?.as_str()?)
        .ok()
        .map(|ts| ts.with_timezone(&Utc))
}

fn texto(valor: Option<&Value>) -> Option<String> {
    valor
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn num(o: &Value, campo: &str) -> u64 {
    o.get(campo).and_then(Value::as_u64).unwrap_or(0)
}

/// Nome da pasta (ultimo componente do caminho), igual a' Dashboard Claude.
pub(crate) fn nome_da_pasta(cwd: &str) -> Option<String> {
    cwd.rsplit(['\\', '/'])
        .find(|parte| !parte.is_empty())
        .map(str::to_string)
}

/// Atualiza o contexto com uma linha do Claude e devolve os tokens dela, se for
/// uma resposta do modelo ainda nao contada.
fn linha_claude(o: &Value, ctx: &mut Contexto) -> Option<Tokens> {
    if ctx.cwd.is_none() {
        ctx.cwd = texto(o.get("cwd"));
    }
    match o.get("type").and_then(Value::as_str)? {
        "session-owner" => {
            if let Some(org) = texto(o.get("organizationUuid")) {
                ctx.conta = Some(org);
            }
            None
        }
        "assistant" => {
            let message = o.get("message")?;
            let id = texto(message.get("id"));
            if id.is_some() && id == ctx.ultimo_id {
                return None;
            }
            ctx.ultimo_id = id;
            if let Some(modelo) = texto(message.get("model")).filter(|m| m != "<synthetic>") {
                ctx.modelo = Some(modelo);
            }
            let usage = message.get("usage")?;
            Some(Tokens {
                entrada: num(usage, "input_tokens"),
                saida: num(usage, "output_tokens"),
                cache_leitura: num(usage, "cache_read_input_tokens"),
                cache_escrita: num(usage, "cache_creation_input_tokens"),
            })
        }
        _ => None,
    }
}

/// Atualiza o contexto com uma linha do Codex e devolve o gasto desde o
/// `token_count` anterior.
fn linha_codex(o: &Value, ctx: &mut Contexto) -> Option<Tokens> {
    let payload = o.get("payload")?;
    match o.get("type").and_then(Value::as_str)? {
        "session_meta" => {
            if ctx.cwd.is_none() {
                ctx.cwd = texto(payload.get("cwd"));
            }
            if let Some(conta) = texto(payload.get("creator_account_id")) {
                ctx.conta = Some(conta);
            }
            None
        }
        "turn_context" => {
            if ctx.cwd.is_none() {
                ctx.cwd = texto(payload.get("cwd"));
            }
            if let Some(modelo) = texto(payload.get("model")) {
                ctx.modelo = Some(modelo);
            }
            None
        }
        "event_msg" if payload.get("type").and_then(Value::as_str) == Some("token_count") => {
            let uso = payload.get("info")?.get("total_token_usage")?;
            let entrada_bruta = num(uso, "input_tokens");
            let cache_leitura = num(uso, "cached_input_tokens");
            let cache_escrita = num(uso, "cache_write_input_tokens");
            let total = Tokens {
                entrada: entrada_bruta.saturating_sub(cache_leitura + cache_escrita),
                saida: num(uso, "output_tokens"),
                cache_leitura,
                cache_escrita,
            };
            let anterior = ctx.total.unwrap_or_default();
            ctx.total = Some(total);
            // Total menor que o anterior: o acumulado recomecou; conta inteiro.
            if total.total() < anterior.total() {
                Some(total)
            } else {
                Some(total.menos(&anterior))
            }
        }
        _ => None,
    }
}

/// Atualiza o contexto com uma linha do Gemini e devolve os tokens dela.
fn linha_gemini(o: &Value, ctx: &mut Contexto) -> Option<Tokens> {
    if o.get("input_tokens").is_none() && o.get("output_tokens").is_none() {
        return None;
    }
    if let Some(modelo) = texto(o.get("model")) {
        ctx.modelo = Some(modelo);
    }
    Some(Tokens {
        entrada: num(o, "input_tokens"),
        saida: num(o, "output_tokens"),
        cache_leitura: num(o, "cache_read_tokens"),
        cache_escrita: 0,
    })
}

fn campo_horario(provedor: Provedor) -> &'static str {
    match provedor {
        Provedor::Gemini => "created_at",
        _ => "timestamp",
    }
}

/// Como ler um arquivo nesta passada.
struct Plano {
    /// Byte onde a leitura comeca.
    inicio: u64,
    /// So' soma linhas que comecam a partir deste byte.
    contar_de: u64,
    /// So' soma linhas com horario a partir deste momento.
    corte: Option<DateTime<Utc>>,
    ctx: Contexto,
}

/// Dados de fora do arquivo que entram no agrupamento.
struct Extra<'a> {
    /// Conta herdada (subagente do Claude), se o arquivo nao diz a dele.
    conta_herdada: Option<&'a str>,
    /// Pasta fixa (Gemini, vinda do `history.jsonl`).
    projeto: Option<&'a str>,
}

/// Le' as linhas completas a partir de `plano.inicio`, soma as que valem e devolve
/// o novo estado do arquivo.
fn ler_arquivo(
    provedor: Provedor,
    caminho: &Path,
    plano: Plano,
    extra: &Extra<'_>,
    contas: &Contas,
    agregado: &mut BTreeMap<Chave, Tokens>,
) -> Option<EstadoArquivo> {
    let mut arquivo = fs::File::open(caminho).ok()?;
    arquivo.seek(SeekFrom::Start(plano.inicio)).ok()?;
    let mut bytes = Vec::new();
    arquivo.read_to_end(&mut bytes).ok()?;
    // So' linhas completas: a ultima pode estar sendo gravada agora.
    let consumido = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
    let mut ctx = plano.ctx;
    let mut pos = plano.inicio;
    for linha in bytes[..consumido].split(|b| *b == b'\n') {
        let comeco = pos;
        pos += linha.len() as u64 + 1;
        if linha.is_empty() {
            continue;
        }
        let Ok(o) = serde_json::from_slice::<Value>(linha) else {
            continue;
        };
        let tokens = match provedor {
            Provedor::Claude => linha_claude(&o, &mut ctx),
            Provedor::Codex => linha_codex(&o, &mut ctx),
            Provedor::Gemini => linha_gemini(&o, &mut ctx),
        };
        let Some(tokens) = tokens.filter(|t| !t.vazio()) else {
            continue;
        };
        if comeco < plano.contar_de {
            continue;
        }
        if let Some(corte) = plano.corte {
            match parse_ts(o.get(campo_horario(provedor))) {
                Some(ts) if ts >= corte => {}
                _ => continue,
            }
        }
        let conta_id = match provedor {
            Provedor::Gemini => Some(CONTA_GEMINI),
            _ => ctx.conta.as_deref().or(extra.conta_herdada),
        };
        let projeto = extra
            .projeto
            .map(str::to_string)
            .or_else(|| ctx.cwd.as_deref().and_then(nome_da_pasta))
            .unwrap_or_else(|| PROJETO_DESCONHECIDO.to_string());
        let chave = Chave {
            provedor,
            conta: contas.rotulo(provedor, conta_id),
            projeto,
            modelo: ctx
                .modelo
                .clone()
                .unwrap_or_else(|| MODELO_DESCONHECIDO.to_string()),
        };
        agregado.entry(chave).or_default().somar(&tokens);
    }
    Some(EstadoArquivo {
        offset: plano.inicio + consumido as u64,
        ctx: Some(ctx),
    })
}

fn listar_jsonl(dir: &Path, saida: &mut Vec<PathBuf>) {
    let Ok(entradas) = fs::read_dir(dir) else {
        return;
    };
    for entrada in entradas.flatten() {
        let caminho = entrada.path();
        match entrada.file_type() {
            Ok(tipo) if tipo.is_dir() => listar_jsonl(&caminho, saida),
            Ok(tipo)
                if tipo.is_file()
                    && caminho.extension().and_then(|e| e.to_str()) == Some("jsonl") =>
            {
                saida.push(caminho)
            }
            _ => {}
        }
    }
}

/// Transcripts do Gemini, com o id da conversa (nome da pasta em `brain/`).
fn listar_gemini(raiz: &Path) -> Vec<(PathBuf, String)> {
    let Ok(entradas) = fs::read_dir(raiz.join("brain")) else {
        return Vec::new();
    };
    entradas
        .flatten()
        .filter_map(|entrada| {
            let id = entrada.file_name().to_string_lossy().to_string();
            let caminho = entrada
                .path()
                .join(".system_generated")
                .join("logs")
                .join("transcript.jsonl");
            caminho.is_file().then_some((caminho, id))
        })
        .collect()
}

/// Pasta de cada conversa do Gemini (`conversationId` -> nome da pasta), pelo
/// `history.jsonl`. Vale a ultima entrada de cada conversa.
fn pastas_gemini(raiz: &Path) -> HashMap<String, String> {
    let mut mapa = HashMap::new();
    let Ok(conteudo) = fs::read_to_string(raiz.join("history.jsonl")) else {
        return mapa;
    };
    for linha in conteudo.lines() {
        let Ok(o) = serde_json::from_str::<Value>(linha) else {
            continue;
        };
        if let (Some(id), Some(pasta)) = (
            texto(o.get("conversationId")),
            texto(o.get("workspace")).as_deref().and_then(nome_da_pasta),
        ) {
            mapa.insert(id, pasta);
        }
    }
    mapa
}

/// Transcript da sessao de um subagente do Claude:
/// `<projeto>/<sessao>/subagents/agent-x.jsonl` -> `<projeto>/<sessao>.jsonl`.
pub(crate) fn transcript_da_sessao(caminho: &Path) -> Option<PathBuf> {
    let pasta = caminho.parent()?;
    if pasta.file_name()? != "subagents" {
        return None;
    }
    Some(pasta.parent()?.with_extension("jsonl"))
}

/// Ultima org (`session-owner`) gravada num transcript do Claude.
fn dono_do_transcript(caminho: &Path) -> Option<String> {
    let conteudo = fs::read_to_string(caminho).ok()?;
    conteudo
        .lines()
        .rev()
        .filter(|linha| linha.contains("\"session-owner\""))
        .find_map(|linha| {
            let o = serde_json::from_str::<Value>(linha).ok()?;
            texto(o.get("organizationUuid"))
        })
}

/// Le' o que entrou nos transcripts desde a leitura anterior e agrupa por
/// provedor + conta + pasta + modelo. Nao grava nada: chame `confirmar` depois do
/// envio.
pub fn ler(config_dir: &Path, fontes: &Fontes, contas: &Contas, agora: DateTime<Utc>) -> Leitura {
    let anterior = ler_estado(config_dir);
    let linha_de_base = anterior.ultima_leitura.is_none();
    let corte_novos = anterior
        .ultima_leitura
        .as_deref()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|ts| ts.with_timezone(&Utc) - Duration::seconds(FOLGA_SEGUNDOS));

    let mut arquivos: Vec<(Provedor, PathBuf, Option<String>)> = Vec::new();
    if !fontes.claude.is_empty() {
        let mut lista = Vec::new();
        for dir in &fontes.claude {
            listar_jsonl(dir, &mut lista);
        }
        // Ordem do texto do caminho: `<sessao>.jsonl` vem antes de
        // `<sessao>/subagents/...` ('.' < '/' e '\\'), entao o subagente herda a
        // conta ja' lida da sessao.
        lista.sort_by_key(|c| c.to_string_lossy().to_string());
        arquivos.extend(lista.into_iter().map(|c| (Provedor::Claude, c, None)));
    }
    if let Some(dir) = &fontes.codex {
        let mut lista = Vec::new();
        listar_jsonl(dir, &mut lista);
        lista.sort();
        arquivos.extend(lista.into_iter().map(|c| (Provedor::Codex, c, None)));
    }
    let mut pastas_gem = HashMap::new();
    if let Some(raiz) = &fontes.gemini {
        let lista = listar_gemini(raiz);
        if !lista.is_empty() {
            pastas_gem = pastas_gemini(raiz);
        }
        arquivos.extend(
            lista
                .into_iter()
                .map(|(c, id)| (Provedor::Gemini, c, Some(id))),
        );
    }

    let mut estado = Estado {
        ultima_leitura: Some(agora.to_rfc3339()),
        arquivos: BTreeMap::new(),
    };
    let mut agregado = BTreeMap::new();

    for (provedor, caminho, conversa) in arquivos {
        let chave = caminho.to_string_lossy().to_string();
        let Ok(tamanho) = fs::metadata(&caminho).map(|m| m.len()) else {
            continue;
        };
        let antes = anterior.arquivos.get(&chave);
        if linha_de_base {
            estado.arquivos.insert(
                chave,
                EstadoArquivo {
                    offset: tamanho,
                    ctx: None,
                },
            );
            continue;
        }
        let plano = match antes {
            Some(a) if tamanho == a.offset => {
                estado.arquivos.insert(chave, a.clone());
                continue;
            }
            Some(a) if tamanho > a.offset => match &a.ctx {
                Some(ctx) => Plano {
                    inicio: a.offset,
                    contar_de: a.offset,
                    corte: None,
                    ctx: ctx.clone(),
                },
                None => Plano {
                    inicio: 0,
                    contar_de: a.offset,
                    corte: None,
                    ctx: Contexto::default(),
                },
            },
            // Arquivo novo ou que encolheu (foi reescrito): do inicio, com corte.
            _ => Plano {
                inicio: 0,
                contar_de: 0,
                corte: corte_novos,
                ctx: Contexto::default(),
            },
        };

        let conta_herdada = match provedor {
            Provedor::Claude => transcript_da_sessao(&caminho).and_then(|sessao| {
                let chave_sessao = sessao.to_string_lossy().to_string();
                estado
                    .arquivos
                    .get(&chave_sessao)
                    .and_then(|e| e.ctx.as_ref())
                    .and_then(|ctx| ctx.conta.clone())
                    .or_else(|| dono_do_transcript(&sessao))
            }),
            _ => None,
        };
        let extra = Extra {
            conta_herdada: conta_herdada.as_deref(),
            projeto: conversa
                .as_ref()
                .and_then(|id| pastas_gem.get(id))
                .map(String::as_str),
        };
        if let Some(novo) = ler_arquivo(provedor, &caminho, plano, &extra, contas, &mut agregado) {
            estado.arquivos.insert(chave, novo);
        } else if let Some(a) = antes {
            // Nao deu para ler agora (arquivo travado?): tenta na proxima.
            estado.arquivos.insert(chave, a.clone());
        }
    }

    Leitura { estado, agregado }
}

/// Corpo de uma linha do Loki.
pub fn corpo(chave: &Chave, tokens: &Tokens) -> Value {
    json!({
        "conta": chave.conta,
        "projeto": chave.projeto,
        "modelo": chave.modelo,
        "entrada": tokens.entrada,
        "saida": tokens.saida,
        "cache_leitura": tokens.cache_leitura,
        "cache_escrita": tokens.cache_escrita,
        "total": tokens.total(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn dir_temp(nome: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("tokens-projeto-{nome}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn anexar(caminho: &Path, linhas: &[String]) {
        fs::create_dir_all(caminho.parent().unwrap()).unwrap();
        let mut f = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(caminho)
            .unwrap();
        for linha in linhas {
            writeln!(f, "{linha}").unwrap();
        }
    }

    fn claude_dono(org: &str) -> String {
        json!({"type":"session-owner","organizationUuid":org}).to_string()
    }

    fn claude_resp(id: &str, ts: &str, entrada: u64, saida: u64) -> String {
        json!({
            "type":"assistant","timestamp":ts,"cwd":"C:\\Projetos\\meu-app",
            "message":{"id":id,"model":"claude-opus-5-5","usage":{
                "input_tokens":entrada,"output_tokens":saida,
                "cache_read_input_tokens":100,"cache_creation_input_tokens":10}}
        })
        .to_string()
    }

    /// A mesma linha com o `cwd` numa subpasta do projeto.
    fn na_subpasta(linha: String) -> String {
        linha.replace("meu-app\"", "meu-app\\\\sub\"")
    }

    fn contas() -> Contas {
        Contas {
            claude: HashMap::from([("org-1".to_string(), "Pessoal".to_string())]),
            codex: HashMap::from([("acc-1".to_string(), "Trabalho".to_string())]),
            gemini: "principal".to_string(),
        }
    }

    fn ts(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    fn so_um(leitura: &Leitura) -> (&Chave, &Tokens) {
        assert_eq!(leitura.agregado.len(), 1, "{:?}", leitura.agregado);
        leitura.agregado.iter().next().unwrap()
    }

    #[test]
    fn claude_primeira_leitura_nao_envia_historico_e_depois_soma_so_o_novo() {
        let base = dir_temp("claude");
        let cfg = base.join("cfg");
        fs::create_dir_all(&cfg).unwrap();
        let projetos = base.join("projects");
        let sessao = projetos.join("C--Projetos-meu-app").join("s1.jsonl");
        anexar(
            &sessao,
            &[
                claude_dono("org-1"),
                claude_resp("m1", "2026-12-10T10:00:00Z", 5, 50),
            ],
        );
        let fontes = Fontes {
            claude: vec![projetos.clone()],
            ..Fontes::default()
        };

        let l1 = ler(&cfg, &fontes, &contas(), ts("2026-12-10T10:01:00Z"));
        assert!(l1.agregado.is_empty());
        confirmar(&cfg, &l1).unwrap();

        // Mesma mensagem repetida (varios blocos) + uma nova, depois de um `cd`
        // para uma subpasta: continua no projeto onde a sessao comecou.
        anexar(
            &sessao,
            &[json!({"type":"user","cwd":"C:\\Projetos\\meu-app\\sub"}).to_string()],
        );
        anexar(
            &sessao,
            &[
                na_subpasta(claude_resp("m2", "2026-12-10T10:02:00Z", 3, 30)),
                na_subpasta(claude_resp("m2", "2026-12-10T10:02:00Z", 3, 30)),
            ],
        );
        let l2 = ler(&cfg, &fontes, &contas(), ts("2026-12-10T10:03:00Z"));
        let (chave, tokens) = so_um(&l2);
        assert_eq!(chave.conta, "Pessoal");
        assert_eq!(chave.projeto, "meu-app");
        assert_eq!(chave.modelo, "claude-opus-5-5");
        assert_eq!(
            *tokens,
            Tokens {
                entrada: 3,
                saida: 30,
                cache_leitura: 100,
                cache_escrita: 10
            }
        );

        // Sem confirmar, a proxima leitura soma o mesmo trecho de novo.
        let l3 = ler(&cfg, &fontes, &contas(), ts("2026-12-10T10:04:00Z"));
        assert_eq!(so_um(&l3).1.saida, 30);
        confirmar(&cfg, &l3).unwrap();
        let l4 = ler(&cfg, &fontes, &contas(), ts("2026-12-10T10:05:00Z"));
        assert!(l4.agregado.is_empty());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn claude_arquivo_novo_ignora_linhas_copiadas_e_subagente_herda_conta() {
        let base = dir_temp("claude-novo");
        let cfg = base.join("cfg");
        fs::create_dir_all(&cfg).unwrap();
        let projetos = base.join("projects");
        fs::create_dir_all(&projetos).unwrap();
        let fontes = Fontes {
            claude: vec![projetos.clone()],
            ..Fontes::default()
        };
        confirmar(
            &cfg,
            &ler(&cfg, &fontes, &contas(), ts("2026-12-10T10:00:00Z")),
        )
        .unwrap();

        // Sessao retomada: copia uma linha antiga e grava uma nova.
        let pasta = projetos.join("C--Projetos-meu-app");
        anexar(
            &pasta.join("s2.jsonl"),
            &[
                claude_dono("org-1"),
                claude_resp("velha", "2026-12-10T09:00:00Z", 1, 1000),
                claude_resp("nova", "2026-12-10T10:01:00Z", 1, 7),
            ],
        );
        // Subagente da sessao, sem session-owner.
        anexar(
            &pasta.join("s2").join("subagents").join("agent-a.jsonl"),
            &[claude_resp("sub", "2026-12-10T10:01:30Z", 1, 5)],
        );
        let l = ler(&cfg, &fontes, &contas(), ts("2026-12-10T10:02:00Z"));
        let (chave, tokens) = so_um(&l);
        assert_eq!(chave.conta, "Pessoal");
        assert_eq!(tokens.saida, 12);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn codex_soma_a_diferenca_do_total_acumulado_e_linha_incompleta_espera() {
        let base = dir_temp("codex");
        let cfg = base.join("cfg");
        fs::create_dir_all(&cfg).unwrap();
        let sessoes = base.join("sessions");
        fs::create_dir_all(&sessoes).unwrap();
        let fontes = Fontes {
            codex: Some(sessoes.clone()),
            ..Fontes::default()
        };
        confirmar(
            &cfg,
            &ler(&cfg, &fontes, &contas(), ts("2026-12-10T10:00:00Z")),
        )
        .unwrap();

        let total = |ts: &str, entrada: u64, cache: u64, saida: u64| {
            json!({"timestamp":ts,"type":"event_msg","payload":{"type":"token_count","info":{
                "total_token_usage":{"input_tokens":entrada,"cached_input_tokens":cache,
                "cache_write_input_tokens":0,"output_tokens":saida}}}})
            .to_string()
        };
        let rollout = sessoes
            .join("2026")
            .join("12")
            .join("10")
            .join("rollout-x.jsonl");
        anexar(
            &rollout,
            &[
                json!({"timestamp":"2026-12-10T10:00:30Z","type":"session_meta","payload":{
                    "cwd":"/home/eu/api","creator_account_id":"acc-1"}})
                .to_string(),
                json!({"timestamp":"2026-12-10T10:00:31Z","type":"turn_context","payload":{
                    "cwd":"/home/eu/api","model":"gpt-6.2"}})
                .to_string(),
                total("2026-12-10T10:00:40Z", 1000, 400, 50),
                total("2026-12-10T10:00:50Z", 1500, 900, 80),
            ],
        );
        // Linha ainda sendo gravada (sem quebra de linha): nao entra.
        let mut f = fs::OpenOptions::new().append(true).open(&rollout).unwrap();
        write!(f, "{{\"timestamp\":\"2026-12-10T10:00:55Z\"").unwrap();
        drop(f);

        let l = ler(&cfg, &fontes, &contas(), ts("2026-12-10T10:01:00Z"));
        let (chave, tokens) = so_um(&l);
        assert_eq!(chave.conta, "Trabalho");
        assert_eq!(chave.projeto, "api");
        assert_eq!(chave.modelo, "gpt-6.2");
        assert_eq!(
            *tokens,
            Tokens {
                entrada: 600,
                saida: 80,
                cache_leitura: 900,
                cache_escrita: 0
            }
        );
        confirmar(&cfg, &l).unwrap();

        // Completa a linha pendente e grava mais um total: so' a diferenca.
        let mut f = fs::OpenOptions::new().append(true).open(&rollout).unwrap();
        writeln!(f, ",\"type\":\"outro\"}}").unwrap();
        drop(f);
        anexar(&rollout, &[total("2026-12-10T10:01:10Z", 2000, 1000, 100)]);
        let l = ler(&cfg, &fontes, &contas(), ts("2026-12-10T10:02:00Z"));
        assert_eq!(
            *so_um(&l).1,
            Tokens {
                entrada: 400,
                saida: 20,
                cache_leitura: 100,
                cache_escrita: 0
            }
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn acha_os_perfis_do_claude_pelo_nome() {
        let home = dir_temp("perfis");
        for nome in [
            ".claude",
            ".claude-trabalho",
            ".claude-sem-projects",
            ".codex",
        ] {
            fs::create_dir_all(home.join(nome)).unwrap();
        }
        fs::create_dir_all(home.join(".claude").join("projects")).unwrap();
        fs::create_dir_all(home.join(".claude-trabalho").join("projects")).unwrap();
        let pastas = pastas_claude(Some(&home));
        assert!(pastas.contains(&home.join(".claude").join("projects")));
        assert!(pastas.contains(&home.join(".claude-trabalho").join("projects")));
        assert!(!pastas
            .iter()
            .any(|p| p.starts_with(home.join(".claude-sem-projects"))));
        assert!(!pastas.iter().any(|p| p.starts_with(home.join(".codex"))));
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn codex_conta_nao_conectada_vai_como_desconhecida() {
        let mut ctx = Contexto::default();
        linha_codex(
            &json!({"type":"session_meta","payload":{"creator_account_id":"outra"}}),
            &mut ctx,
        );
        assert_eq!(
            contas().rotulo(Provedor::Codex, ctx.conta.as_deref()),
            CONTA_DESCONHECIDA
        );
    }

    #[test]
    fn gemini_usa_a_pasta_do_history() {
        let base = dir_temp("gemini");
        let cfg = base.join("cfg");
        fs::create_dir_all(&cfg).unwrap();
        let raiz = base.join("antigravity-cli");
        fs::create_dir_all(raiz.join("brain")).unwrap();
        let fontes = Fontes {
            gemini: Some(raiz.clone()),
            ..Fontes::default()
        };
        confirmar(
            &cfg,
            &ler(&cfg, &fontes, &contas(), ts("2026-12-10T10:00:00Z")),
        )
        .unwrap();

        anexar(
            &raiz.join("history.jsonl"),
            &[
                json!({"display":"oi","workspace":"C:\\Projetos\\HomeLab","conversationId":"c1"})
                    .to_string(),
            ],
        );
        anexar(
            &raiz
                .join("brain")
                .join("c1")
                .join(".system_generated")
                .join("logs")
                .join("transcript.jsonl"),
            &[
                json!({"source":"USER_EXPLICIT","type":"USER_INPUT","created_at":"2026-12-10T10:00:10Z"}).to_string(),
                json!({"source":"MODEL","type":"PLANNER_RESPONSE","created_at":"2026-12-10T10:00:20Z",
                    "model":"gemini-4-neon","input_tokens":10,"cache_read_tokens":5,"output_tokens":2}).to_string(),
            ],
        );
        let l = ler(&cfg, &fontes, &contas(), ts("2026-12-10T10:01:00Z"));
        let (chave, tokens) = so_um(&l);
        assert_eq!(chave.provedor, Provedor::Gemini);
        assert_eq!(chave.conta, "principal");
        assert_eq!(chave.projeto, "HomeLab");
        assert_eq!(tokens.total(), 17);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn arquivo_da_linha_de_base_que_cresce_monta_o_contexto_do_inicio() {
        let base = dir_temp("base-cresce");
        let cfg = base.join("cfg");
        fs::create_dir_all(&cfg).unwrap();
        let projetos = base.join("projects");
        let sessao = projetos.join("p").join("s.jsonl");
        anexar(
            &sessao,
            &[
                claude_dono("org-1"),
                claude_resp("m1", "2026-12-10T09:00:00Z", 1, 1),
            ],
        );
        let fontes = Fontes {
            claude: vec![projetos.clone()],
            ..Fontes::default()
        };
        confirmar(
            &cfg,
            &ler(&cfg, &fontes, &contas(), ts("2026-12-10T10:00:00Z")),
        )
        .unwrap();
        anexar(&sessao, &[claude_resp("m2", "2026-12-10T10:00:30Z", 1, 9)]);
        let l = ler(&cfg, &fontes, &contas(), ts("2026-12-10T10:01:00Z"));
        let (chave, tokens) = so_um(&l);
        assert_eq!(chave.conta, "Pessoal");
        assert_eq!(tokens.saida, 9);
        let _ = fs::remove_dir_all(&base);
    }
}
