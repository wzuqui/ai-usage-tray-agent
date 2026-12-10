// Metricas dos Dashboards (Claude, Codex e Gemini) num banco de series temporais
// embutido (tsink), na pasta `metricas/` do config_dir. Antes, cada abertura dos
// dashboards relia TODOS os transcripts e somava tudo de novo; agora:
//
//   1. Importacao (`ingerir`): uma thread em segundo plano le os transcripts que
//      mudaram (os leitores de cada provedor transformam o arquivo em eventos com
//      horario) e grava SO' os eventos novos. Na primeira vez (logo apos a
//      atualizacao do app), importa tudo o que existe na maquina, inclusive o
//      resumo do `stats-cache.json` do Claude para os dias cujos transcripts ja'
//      foram apagados. O progresso e' exposto para a tela ("Importando… 40%").
//   2. Consulta (`consultar`): soma direto no banco, por hora ou por dia, no
//      periodo pedido — sem reler arquivo nenhum.
//
// Modelo no banco (timestamps em MICROssegundos, UTC):
//   dash_tokens  {provedor, conta, projeto, modelo, tipo}  valor = tokens
//                tipo = entrada | saida | cache_leitura | cache_escrita
//   dash_msgs    {provedor, conta, projeto, papel}          valor = 1
//                papel = usuario | modelo | total (resumo, sem a divisao)
//   dash_tools   {provedor, conta, projeto, ferramenta}     valor = 1
//   dash_sessoes {provedor, conta, projeto}                 valor = 1
// Os pontos que vem do resumo do Claude levam tambem `origem = resumo` (sem conta
// nem projeto, com o horario no meio-dia local). `conta` vazia = desconhecida.
//
// O tsink guarda UM valor por (serie, instante): dois eventos no mesmo
// milissegundo apagariam um ao outro. Por isso o instante vai em microssegundos,
// com um deslocamento (0..999 µs) derivado do arquivo e da posicao do evento nele.
//
// Importacao incremental: o estado (`metricas/estado.json`) guarda, por arquivo,
// o tamanho e a data de modificacao lidos e QUANTOS eventos ja' foram gravados.
// Um arquivo que mudou e' relido inteiro (os leitores precisam do contexto: pasta
// da sessao, total acumulado do Codex) e so' os eventos alem dessa contagem vao
// para o banco — os transcripts so' crescem. A ultima linha incompleta (o CLI
// ainda escrevendo) fica para a proxima leitura. Um arquivo que ENCOLHEU (raro)
// continua da contagem anterior, o que pode perder ou repetir alguns eventos dele.
// O estado e' gravado depois do lote no banco: uma queda entre os dois pode
// repetir aquele lote na proxima leitura.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, UNIX_EPOCH};

use chrono::{Local, NaiveDate, TimeZone, Timelike};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tsink::{
    Aggregation, DataPoint, Label, QueryOptions, Row, SeriesMatcher, SeriesSelection, Storage,
    TimestampPrecision,
};

use crate::contas::{gravar_atomico, Provedor};

// ---- Eventos (formato comum dos leitores) ----------------------------------

/// Tokens de um evento. `entrada` nao inclui o cache.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Tokens4 {
    pub entrada: u64,
    pub saida: u64,
    pub cache_leitura: u64,
    pub cache_escrita: u64,
}

impl Tokens4 {
    pub fn total(&self) -> u64 {
        self.entrada + self.saida + self.cache_leitura + self.cache_escrita
    }

    #[cfg(test)]
    pub fn somar(&mut self, outro: &Tokens4) {
        self.entrada += outro.entrada;
        self.saida += outro.saida;
        self.cache_leitura += outro.cache_leitura;
        self.cache_escrita += outro.cache_escrita;
    }

    pub fn menos(&self, anterior: &Tokens4) -> Tokens4 {
        Tokens4 {
            entrada: self.entrada.saturating_sub(anterior.entrada),
            saida: self.saida.saturating_sub(anterior.saida),
            cache_leitura: self.cache_leitura.saturating_sub(anterior.cache_leitura),
            cache_escrita: self.cache_escrita.saturating_sub(anterior.cache_escrita),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Tipo {
    Mensagem {
        usuario: bool,
    },
    /// Nome da ferramenta (vazio quando o transcript nao diz).
    Ferramenta(String),
    Tokens {
        modelo: String,
        t: Tokens4,
    },
}

/// Um evento de um transcript, com o instante (ms, UTC) e o projeto da sessao.
#[derive(Debug, Clone, PartialEq)]
pub struct Evento {
    pub ts: i64,
    pub projeto: String,
    pub tipo: Tipo,
}

/// Inicio de uma sessao (ms, UTC). `id` deduplica entre arquivos.
#[derive(Debug, Clone, PartialEq)]
pub struct Sessao {
    pub id: String,
    pub ts: i64,
    pub projeto: String,
}

/// O que um leitor extrai de um arquivo.
#[derive(Debug, Clone, Default)]
pub struct Leitura {
    pub eventos: Vec<Evento>,
    /// Conta dona (org do Claude, account_id do Codex), se o arquivo diz.
    pub dono: Option<String>,
    pub sessoes: Vec<Sessao>,
}

/// Um dia do resumo do `stats-cache.json` do Claude ("AAAA-MM-DD", fuso local).
#[derive(Debug, Clone, Default)]
pub struct ResumoDia {
    pub data: String,
    pub mensagens: u64,
    pub ferramentas: u64,
    pub sessoes: u64,
    pub modelos: Vec<(String, Tokens4)>,
}

/// RFC 3339 -> ms desde a epoca.
pub fn ms_de_iso(ts: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(ts)
        .ok()
        .map(|d| d.timestamp_millis())
}

// ---- Banco -----------------------------------------------------------------

const M_TOKENS: &str = "dash_tokens";
const M_MSGS: &str = "dash_msgs";
const M_TOOLS: &str = "dash_tools";
const M_SESSOES: &str = "dash_sessoes";
const METRICAS: [&str; 4] = [M_TOKENS, M_MSGS, M_TOOLS, M_SESSOES];

/// Versao do formato dos dados (metricas/labels/unidade). Suba ao mudar e
/// trate a migracao (ver `historico::abrir_tsink`).
const VERSAO_FORMATO: u32 = 1;
const ARQUIVO_ESTADO: &str = "estado.json";
const US_POR_MS: i64 = 1000;
const HORA_US: i64 = 3_600_000_000;
const DIA_MS: i64 = 86_400_000;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct EstadoArquivo {
    /// Bytes ja' processados (ate' a ultima linha completa).
    tamanho: u64,
    /// Data de modificacao (ms) na ultima leitura.
    mtime: i64,
    /// Quantos eventos do arquivo ja' estao no banco.
    eventos: usize,
    /// Conta dona, para os subagentes do Claude herdarem.
    dono: Option<String>,
    /// Instante (ms) do primeiro evento.
    primeiro: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Estado {
    formato: u32,
    /// A importacao inicial terminou ao menos uma vez.
    concluido: bool,
    arquivos: HashMap<String, EstadoArquivo>,
    /// Sessoes ja' gravadas ("<provedor>:<id>").
    sessoes: HashSet<String>,
    /// Pastas do Claude cujo resumo (`stats-cache.json`) ja' foi importado.
    resumo_importado: HashSet<String>,
}

/// Banco das metricas dos dashboards + importacao.
pub struct Metricas {
    dir: PathBuf,
    storage: Mutex<Option<Arc<dyn Storage>>>,
    retencao_dias: Mutex<u32>,
    estado: Mutex<Option<Estado>>,
    /// Uma importacao por vez (a thread e a consulta disputam).
    ingerindo: Mutex<()>,
    feitos: AtomicUsize,
    total: AtomicUsize,
    rodando: AtomicBool,
    erro: Mutex<Option<String>>,
}

fn trava<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Metricas {
    pub fn novo(dir: PathBuf) -> Self {
        Self {
            dir,
            storage: Mutex::new(None),
            retencao_dias: Mutex::new(0),
            estado: Mutex::new(None),
            ingerindo: Mutex::new(()),
            feitos: AtomicUsize::new(0),
            total: AtomicUsize::new(0),
            rodando: AtomicBool::new(false),
            erro: Mutex::new(None),
        }
    }

    fn storage(&self) -> Option<Arc<dyn Storage>> {
        trava(&self.storage).clone()
    }

    /// Abre (ou reabre, se a retencao mudou) o banco. Reduzir a retencao apaga na
    /// hora o que ficou de fora. 0 = sem limite.
    pub fn configurar(&self, retencao_dias: u32) {
        let mut storage = trava(&self.storage);
        let mut atual = trava(&self.retencao_dias);
        if storage.is_some() && *atual == retencao_dias {
            return;
        }
        let reduziu =
            storage.is_some() && retencao_dias != 0 && (*atual == 0 || retencao_dias < *atual);
        if let Some(antigo) = storage.take() {
            let _ = antigo.close();
        }
        match crate::historico::abrir_tsink(
            &self.dir,
            retencao_dias,
            TimestampPrecision::Microseconds,
            VERSAO_FORMATO,
        ) {
            Ok((novo, _)) => {
                if reduziu {
                    let corte_ms = agora_ms() - i64::from(retencao_dias) * DIA_MS;
                    for m in METRICAS {
                        let sel = SeriesSelection::new()
                            .with_metric(m)
                            .with_time_range(i64::MIN / 2, corte_ms * US_POR_MS);
                        let _ = novo.delete_series(&sel);
                    }
                }
                *storage = Some(novo);
                *atual = retencao_dias;
                *trava(&self.erro) = None;
            }
            Err(e) => *trava(&self.erro) = Some(e),
        }
    }

    pub fn fechar(&self) {
        let _trava = trava(&self.ingerindo);
        if let Some(s) = trava(&self.storage).take() {
            let _ = s.close();
        }
    }

    pub fn erro(&self) -> Option<String> {
        trava(&self.erro).clone()
    }

    pub fn bytes_em_disco(&self) -> u64 {
        crate::historico::tamanho_pasta(&self.dir)
    }

    /// Progresso da importacao, para a tela.
    pub fn importacao(&self) -> Value {
        let concluido = trava(&self.estado).as_ref().is_some_and(|e| e.concluido);
        json!({
            "concluida": concluido,
            "rodando": self.rodando.load(Ordering::Relaxed),
            "feitos": self.feitos.load(Ordering::Relaxed),
            "total": self.total.load(Ordering::Relaxed),
        })
    }

    fn carregar_estado(&self) -> Estado {
        if let Some(e) = trava(&self.estado).clone() {
            return e;
        }
        let estado: Estado = fs::read_to_string(self.dir.join(ARQUIVO_ESTADO))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        *trava(&self.estado) = Some(estado.clone());
        estado
    }

    fn salvar_estado(&self, estado: &Estado) {
        *trava(&self.estado) = Some(estado.clone());
        if let Ok(texto) = serde_json::to_string(estado) {
            let _ = gravar_atomico(&self.dir.join(ARQUIVO_ESTADO), &texto);
        }
    }

    /// Apaga as metricas e o estado: a proxima importacao recomeca do zero, a
    /// partir dos arquivos que ainda existem.
    pub fn reimportar(&self) -> Result<(), String> {
        let _trava = trava(&self.ingerindo);
        if let Some(storage) = self.storage() {
            for m in METRICAS {
                storage
                    .delete_series(&SeriesSelection::new().with_metric(m))
                    .map_err(|e| format!("falha ao apagar as métricas: {e}"))?;
            }
        }
        let vazio = Estado {
            formato: VERSAO_FORMATO,
            ..Estado::default()
        };
        self.salvar_estado(&vazio);
        Ok(())
    }

    /// Importa o que mudou nos transcripts desde a ultima vez. Se outra
    /// importacao ja' estiver rodando, volta na hora (sem esperar).
    pub fn ingerir(&self) {
        let Ok(_trava) = self.ingerindo.try_lock() else {
            return;
        };
        let Some(storage) = self.storage() else {
            return;
        };
        let fontes = Fontes::da_maquina();
        self.rodando.store(true, Ordering::Relaxed);
        ingerir_fontes(self, &storage, &fontes);
        self.rodando.store(false, Ordering::Relaxed);
    }

    /// Soma as metricas de um provedor no periodo `[de, ate]` (ms). `conta`
    /// filtra pela conta (org do Claude, account_id do Codex); `None` = todas,
    /// incluindo o resumo e o que nao tem conta.
    pub fn consultar(&self, provedor: Provedor, conta: Option<&str>, de: i64, ate: i64) -> Value {
        let por_hora = ate - de <= 2 * DIA_MS;
        let periodo = self.agregar(provedor, conta, de, ate, por_hora);
        let fim = agora_ms();
        let trinta = self.agregar(provedor, conta, fim - 30 * DIA_MS, fim, false);
        let resumo30 = trinta.resumo();
        json!({
            "generatedAt": Local::now().to_rfc3339(),
            "granularidade": if por_hora { "hora" } else { "dia" },
            "de": de,
            "ate": ate,
            "days": periodo.dias_json(),
            "sessoes": periodo.sessoes,
            "sessoesPorHora": periodo.por_hora,
            "resumo30": resumo30,
            "importacao": self.importacao(),
            "erro": self.erro(),
        })
    }

    fn agregar(
        &self,
        provedor: Provedor,
        conta: Option<&str>,
        de: i64,
        ate: i64,
        por_hora: bool,
    ) -> Agregado {
        let mut ag = Agregado::default();
        let Some(storage) = self.storage() else {
            return ag;
        };
        // Conta escolhida sem identificador: nenhum transcript e' dela.
        if conta == Some("") || ate <= de {
            return ag;
        }
        let (de_us, ate_us) = (de * US_POR_MS, (ate + 1) * US_POR_MS);
        // Faixas de 15 min alinham com qualquer fuso (inclusive :30/:45); acima de
        // ~3 meses, faixas de 1 h (a diferenca nos fusos quebrados e' desprezivel).
        let faixa = if ate - de <= 92 * DIA_MS {
            HORA_US / 4
        } else {
            HORA_US
        };
        let chave = |ts_us: i64| -> String {
            let local = Local
                .timestamp_micros(ts_us)
                .single()
                .unwrap_or_else(|| Local.timestamp_micros(ts_us).earliest().unwrap_or_default());
            if por_hora {
                local.format("%Y-%m-%dT%H").to_string()
            } else {
                local.format("%Y-%m-%d").to_string()
            }
        };
        for metrica in METRICAS {
            let mut sel = SeriesSelection::new()
                .with_metric(metrica)
                .with_matcher(SeriesMatcher::equal("provedor", provedor.chave()))
                .with_time_range(de_us, ate_us);
            if let Some(c) = conta {
                sel = sel.with_matcher(SeriesMatcher::equal("conta", c));
            }
            let Ok(series) = storage.select_series(&sel) else {
                continue;
            };
            for serie in series {
                let opcoes = QueryOptions::new(de_us, ate_us)
                    .with_labels(serie.labels.clone())
                    .with_downsample(faixa, Aggregation::Sum);
                let Ok(pontos) = storage.select_with_options(metrica, opcoes) else {
                    continue;
                };
                let rotulo = |nome: &str| -> &str {
                    serie
                        .labels
                        .iter()
                        .find(|l| l.name == nome)
                        .map_or("", |l| l.value.as_str())
                };
                let resumo = rotulo("origem") == "resumo";
                for p in pontos {
                    let Some(v) = p.value.as_f64() else { continue };
                    let n = v.max(0.0).round() as u64;
                    if n == 0 {
                        continue;
                    }
                    let b = ag.dias.entry(chave(p.timestamp)).or_default();
                    let projeto = rotulo("projeto");
                    match metrica {
                        M_TOKENS => {
                            let m = b.modelos.entry(rotulo("modelo").to_string()).or_default();
                            match rotulo("tipo") {
                                "entrada" => m.entrada += n,
                                "saida" => m.saida += n,
                                "cache_leitura" => m.cache_leitura += n,
                                "cache_escrita" => m.cache_escrita += n,
                                _ => {}
                            }
                            if !projeto.is_empty() {
                                let acc = b.projetos.entry(projeto.to_string()).or_default();
                                match rotulo("tipo") {
                                    "entrada" | "saida" => acc.1 += n,
                                    _ => acc.2 += n,
                                }
                            }
                        }
                        M_MSGS => {
                            b.msgs += n;
                            if rotulo("papel") == "usuario" {
                                b.msgs_usuario += n;
                            }
                            if !projeto.is_empty() {
                                b.projetos.entry(projeto.to_string()).or_default().0 += n;
                            }
                        }
                        M_TOOLS => {
                            b.tools += n;
                            let nome = rotulo("ferramenta");
                            if !nome.is_empty() {
                                *b.tools_por_nome.entry(nome.to_string()).or_default() += n;
                            }
                        }
                        M_SESSOES => {
                            b.sessoes += n;
                            ag.sessoes += n;
                            if !resumo {
                                let hora = Local
                                    .timestamp_micros(p.timestamp)
                                    .single()
                                    .map_or(0, |d| d.hour() as usize);
                                ag.por_hora[hora.min(23)] += n;
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        ag
    }
}

#[derive(Debug, Default)]
struct Balde {
    msgs: u64,
    msgs_usuario: u64,
    tools: u64,
    sessoes: u64,
    modelos: BTreeMap<String, Tokens4>,
    tools_por_nome: BTreeMap<String, u64>,
    /// projeto -> (mensagens, tokens entrada+saida, tokens de cache)
    projetos: BTreeMap<String, (u64, u64, u64)>,
}

#[derive(Debug, Default)]
struct Agregado {
    dias: BTreeMap<String, Balde>,
    sessoes: u64,
    por_hora: [u64; 24],
}

impl Agregado {
    /// Baldes no formato que a UI ja' usava (`date` = dia ou "dia T hora").
    fn dias_json(&self) -> Vec<Value> {
        self.dias
            .iter()
            .map(|(chave, b)| {
                let modelos: serde_json::Map<String, Value> = b
                    .modelos
                    .iter()
                    .map(|(m, t)| {
                        (
                            m.clone(),
                            json!({ "in": t.entrada, "out": t.saida, "cacheRead": t.cache_leitura, "cacheCreate": t.cache_escrita }),
                        )
                    })
                    .collect();
                let projetos: serde_json::Map<String, Value> = b
                    .projetos
                    .iter()
                    .map(|(p, (msgs, tokens, cache))| {
                        (p.clone(), json!({ "msgs": msgs, "tokens": tokens, "cache": cache }))
                    })
                    .collect();
                json!({
                    "date": chave,
                    "msgs": b.msgs,
                    "userMsgs": b.msgs_usuario,
                    "tools": b.tools,
                    "sessions": b.sessoes,
                    "models": modelos,
                    "toolsByName": b.tools_por_nome,
                    "projects": projetos,
                })
            })
            .collect()
    }

    /// Totais para os cards do topo da tela Dashboards.
    fn resumo(&self) -> Value {
        let mut modelos: HashMap<&str, u64> = HashMap::new();
        let mut mensagens = 0;
        let mut cache = 0;
        for b in self.dias.values() {
            mensagens += b.msgs;
            for (m, t) in &b.modelos {
                *modelos.entry(m.as_str()).or_default() += t.entrada + t.saida;
                cache += t.cache_leitura + t.cache_escrita;
            }
        }
        let tokens: u64 = modelos.values().sum();
        let modelo = modelos
            .iter()
            .max_by_key(|(_, v)| **v)
            .map(|(m, _)| m.to_string());
        json!({ "tokens": tokens, "cache": cache, "mensagens": mensagens, "sessoes": self.sessoes, "modelo": modelo })
    }
}

// ---- Importacao ------------------------------------------------------------

/// Onde procurar os arquivos de cada provedor. Campo a campo para os testes
/// apontarem para pastas temporarias.
#[derive(Debug, Clone, Default)]
pub struct Fontes {
    /// Pastas de configuracao do Claude (cada uma com `projects/` e `stats-cache.json`).
    pub claude: Vec<PathBuf>,
    /// `~/.codex/sessions`.
    pub codex: Option<PathBuf>,
    /// `~/.gemini/antigravity-cli/brain`.
    pub gemini: Option<PathBuf>,
}

impl Fontes {
    pub fn da_maquina() -> Self {
        Self {
            claude: crate::usage_dashboard::pastas(),
            codex: crate::codex_local_dashboard::pasta(),
            gemini: crate::gemini_dashboard::pasta(),
        }
    }
}

struct Arquivo {
    provedor: Provedor,
    caminho: PathBuf,
    /// Pasta de configuracao do Claude (para o resumo); vazia nos demais.
    pasta: PathBuf,
}

fn listar(fontes: &Fontes) -> Vec<Arquivo> {
    let mut lista = Vec::new();
    for pasta in &fontes.claude {
        let mut arqs = crate::usage_dashboard::arquivos(pasta);
        // Sessoes antes dos subagentes: o subagente herda a conta da sessao.
        arqs.sort_by_key(|p| crate::tokens_projeto::transcript_da_sessao(p).is_some());
        lista.extend(arqs.into_iter().map(|caminho| Arquivo {
            provedor: Provedor::Claude,
            caminho,
            pasta: pasta.clone(),
        }));
    }
    if let Some(raiz) = &fontes.codex {
        lista.extend(
            crate::codex_local_dashboard::arquivos(raiz)
                .into_iter()
                .map(|caminho| Arquivo {
                    provedor: Provedor::Codex,
                    caminho,
                    pasta: PathBuf::new(),
                }),
        );
    }
    if let Some(raiz) = &fontes.gemini {
        lista.extend(
            crate::gemini_dashboard::arquivos(raiz)
                .into_iter()
                .map(|caminho| Arquivo {
                    provedor: Provedor::Gemini,
                    caminho,
                    pasta: PathBuf::new(),
                }),
        );
    }
    lista
}

fn semente(caminho: &str) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    caminho.hash(&mut h);
    h.finish()
}

/// Instante em µs com o deslocamento que separa eventos do mesmo milissegundo.
fn ts_us(ms: i64, semente: u64, idx: usize) -> i64 {
    ms * US_POR_MS + (semente.wrapping_add(idx as u64) % 1000) as i64
}

fn labels(provedor: Provedor, conta: &str, projeto: &str, extra: &[(&str, &str)]) -> Vec<Label> {
    let mut l = vec![
        Label::new("provedor", provedor.chave()),
        Label::new("conta", conta),
        Label::new("projeto", projeto),
    ];
    l.extend(extra.iter().map(|(k, v)| Label::new(*k, *v)));
    l
}

fn linhas_do_evento(provedor: Provedor, conta: &str, ev: &Evento, ts: i64, out: &mut Vec<Row>) {
    match &ev.tipo {
        Tipo::Mensagem { usuario } => {
            let papel = if *usuario { "usuario" } else { "modelo" };
            out.push(Row::with_labels(
                M_MSGS,
                labels(provedor, conta, &ev.projeto, &[("papel", papel)]),
                DataPoint::new(ts, 1.0),
            ));
        }
        Tipo::Ferramenta(nome) => out.push(Row::with_labels(
            M_TOOLS,
            labels(provedor, conta, &ev.projeto, &[("ferramenta", nome)]),
            DataPoint::new(ts, 1.0),
        )),
        Tipo::Tokens { modelo, t } => {
            for (tipo, n) in [
                ("entrada", t.entrada),
                ("saida", t.saida),
                ("cache_leitura", t.cache_leitura),
                ("cache_escrita", t.cache_escrita),
            ] {
                if n > 0 {
                    out.push(Row::with_labels(
                        M_TOKENS,
                        labels(
                            provedor,
                            conta,
                            &ev.projeto,
                            &[("modelo", modelo), ("tipo", tipo)],
                        ),
                        DataPoint::new(ts, n as f64),
                    ));
                }
            }
        }
    }
}

fn ingerir_fontes(m: &Metricas, storage: &Arc<dyn Storage>, fontes: &Fontes) {
    let mut estado = m.carregar_estado();
    if estado.formato == 0 {
        estado.formato = VERSAO_FORMATO;
    }
    let arquivos = listar(fontes);
    let projetos_gemini = fontes
        .gemini
        .as_deref()
        .map(crate::gemini_dashboard::projetos_das_conversas)
        .unwrap_or_default();
    m.total.store(arquivos.len(), Ordering::Relaxed);
    m.feitos.store(0, Ordering::Relaxed);

    let mut ultimo_salvo = Instant::now();
    let mut sujo = false;
    for (i, arq) in arquivos.iter().enumerate() {
        m.feitos.store(i, Ordering::Relaxed);
        let chave = arq.caminho.to_string_lossy().to_string();
        let Ok(meta) = fs::metadata(&arq.caminho) else {
            continue;
        };
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_millis() as i64);
        let anterior = estado.arquivos.get(&chave).cloned();
        if anterior
            .as_ref()
            .is_some_and(|a| a.tamanho == meta.len() && a.mtime == mtime)
        {
            continue;
        }
        let Ok(bytes) = fs::read(&arq.caminho) else {
            continue;
        };
        // So' ate' a ultima linha completa: a incompleta fica para a proxima vez.
        let fim = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |p| p + 1);
        if anterior.as_ref().is_some_and(|a| a.tamanho == fim as u64) {
            continue;
        }
        let texto = String::from_utf8_lossy(&bytes[..fim]);
        let leitura = match arq.provedor {
            Provedor::Claude => crate::usage_dashboard::ler(&texto),
            Provedor::Codex => crate::codex_local_dashboard::ler(&texto, &chave),
            Provedor::Gemini => {
                let id = crate::gemini_dashboard::conversa_do_transcript(&arq.caminho)
                    .unwrap_or_else(|| chave.clone());
                let projeto = projetos_gemini.get(&id).cloned().unwrap_or_default();
                crate::gemini_dashboard::ler(&texto, &id, &projeto)
            }
        };
        let dono = leitura
            .dono
            .clone()
            .or_else(|| {
                let sessao = crate::tokens_projeto::transcript_da_sessao(&arq.caminho)?;
                estado
                    .arquivos
                    .get(sessao.to_string_lossy().as_ref())?
                    .dono
                    .clone()
            })
            .or_else(|| anterior.as_ref().and_then(|a| a.dono.clone()));
        let conta = match arq.provedor {
            Provedor::Gemini => String::new(),
            _ => dono.clone().unwrap_or_default(),
        };

        let ja = anterior
            .as_ref()
            .map_or(0, |a| a.eventos)
            .min(leitura.eventos.len());
        let s = semente(&chave);
        let mut linhas: Vec<Row> = Vec::new();
        for (idx, ev) in leitura.eventos.iter().enumerate().skip(ja) {
            linhas_do_evento(arq.provedor, &conta, ev, ts_us(ev.ts, s, idx), &mut linhas);
        }
        let mut novas_sessoes = Vec::new();
        for (k, sessao) in leitura.sessoes.iter().enumerate() {
            let id = format!("{}:{}", arq.provedor.chave(), sessao.id);
            if estado.sessoes.contains(&id) {
                continue;
            }
            linhas.push(Row::with_labels(
                M_SESSOES,
                labels(arq.provedor, &conta, &sessao.projeto, &[]),
                DataPoint::new(ts_us(sessao.ts, s, leitura.eventos.len() + k), 1.0),
            ));
            novas_sessoes.push(id);
        }
        if !linhas.is_empty() {
            if let Err(e) = storage.insert_rows(&linhas) {
                *trava(&m.erro) = Some(format!("falha ao gravar as métricas: {e}"));
                continue;
            }
        }
        estado.sessoes.extend(novas_sessoes);
        estado.arquivos.insert(
            chave,
            EstadoArquivo {
                tamanho: fim as u64,
                mtime,
                eventos: leitura.eventos.len(),
                dono,
                primeiro: leitura.eventos.iter().map(|e| e.ts).min(),
            },
        );
        sujo = true;
        if ultimo_salvo.elapsed() > Duration::from_secs(2) {
            m.salvar_estado(&estado);
            ultimo_salvo = Instant::now();
            sujo = false;
        }
    }
    m.feitos.store(arquivos.len(), Ordering::Relaxed);

    // Arquivos apagados (cleanup do Claude): os dados ficam no banco; o estado
    // deles sai, para nao crescer sem fim.
    let existentes: HashSet<String> = arquivos
        .iter()
        .map(|a| a.caminho.to_string_lossy().to_string())
        .collect();
    let antes = estado.arquivos.len();
    estado.arquivos.retain(|k, _| existentes.contains(k));
    sujo |= estado.arquivos.len() != antes;

    for pasta in &fontes.claude {
        let chave_pasta = pasta.to_string_lossy().to_string();
        if estado.resumo_importado.contains(&chave_pasta) {
            continue;
        }
        let primeiro = arquivos
            .iter()
            .filter(|a| a.pasta == *pasta)
            .filter_map(|a| {
                estado
                    .arquivos
                    .get(a.caminho.to_string_lossy().as_ref())?
                    .primeiro
            })
            .min();
        if importar_resumo(storage, pasta, primeiro).is_ok() {
            estado.resumo_importado.insert(chave_pasta);
            sujo = true;
        }
    }

    if !estado.concluido {
        estado.concluido = true;
        sujo = true;
    }
    if sujo {
        m.salvar_estado(&estado);
    }
}

/// Grava o resumo do `stats-cache.json` de uma pasta do Claude, so' para os dias
/// ANTES do primeiro transcript que ainda existe (`primeiro`, ms): os dias com
/// transcript ja' entraram em detalhe, com conta e projeto.
fn importar_resumo(
    storage: &Arc<dyn Storage>,
    pasta: &Path,
    primeiro: Option<i64>,
) -> Result<(), String> {
    let Some(dias) = crate::usage_dashboard::resumo(pasta) else {
        return Ok(());
    };
    let limite = primeiro
        .and_then(|ms| Local.timestamp_millis_opt(ms).single())
        .map(|d| d.format("%Y-%m-%d").to_string());
    let s = semente(&pasta.to_string_lossy());
    let mut linhas = Vec::new();
    for dia in dias {
        if limite.as_ref().is_some_and(|l| dia.data >= *l) {
            continue;
        }
        let Some(meio_dia) = NaiveDate::parse_from_str(&dia.data, "%Y-%m-%d")
            .ok()
            .and_then(|d| d.and_hms_opt(12, 0, 0))
            .and_then(|d| Local.from_local_datetime(&d).earliest())
        else {
            continue;
        };
        let ms = meio_dia.timestamp_millis();
        let resumo = [("origem", "resumo")];
        let l = |extra: &[(&str, &str)]| {
            let mut v = labels(Provedor::Claude, "", "", &resumo);
            v.extend(extra.iter().map(|(k, val)| Label::new(*k, *val)));
            v
        };
        let mut k = 0usize;
        let mut ts = || {
            k += 1;
            ts_us(ms, s, k)
        };
        if dia.mensagens > 0 {
            linhas.push(Row::with_labels(
                M_MSGS,
                l(&[("papel", "total")]),
                DataPoint::new(ts(), dia.mensagens as f64),
            ));
        }
        if dia.ferramentas > 0 {
            linhas.push(Row::with_labels(
                M_TOOLS,
                l(&[("ferramenta", "")]),
                DataPoint::new(ts(), dia.ferramentas as f64),
            ));
        }
        if dia.sessoes > 0 {
            linhas.push(Row::with_labels(
                M_SESSOES,
                l(&[]),
                DataPoint::new(ts(), dia.sessoes as f64),
            ));
        }
        for (modelo, t) in &dia.modelos {
            for (tipo, n) in [
                ("entrada", t.entrada),
                ("saida", t.saida),
                ("cache_leitura", t.cache_leitura),
                ("cache_escrita", t.cache_escrita),
            ] {
                if n > 0 {
                    linhas.push(Row::with_labels(
                        M_TOKENS,
                        l(&[("modelo", modelo), ("tipo", tipo)]),
                        DataPoint::new(ts(), n as f64),
                    ));
                }
            }
        }
    }
    if linhas.is_empty() {
        return Ok(());
    }
    storage
        .insert_rows(&linhas)
        .map_err(|e| format!("falha ao gravar o resumo: {e}"))
}

fn agora_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pasta_temp(nome: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("aiusage-metricas-{nome}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn linha_claude(tipo: &str, ts: &str, extra: &str) -> String {
        format!(
            r#"{{"type":"{tipo}","cwd":"/p/api","sessionId":"s1","timestamp":"{ts}","message":{{{extra}}}}}"#
        )
    }

    fn assistente(ts: &str, tokens: u64) -> String {
        linha_claude(
            "assistant",
            ts,
            &format!(
                r#""model":"claude-opus-4-8","usage":{{"input_tokens":{tokens},"output_tokens":1}},"content":[{{"type":"tool_use","name":"Bash"}}]"#
            ),
        )
    }

    fn total_tokens(v: &Value) -> u64 {
        v["days"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|d| {
                d["models"]
                    .as_object()
                    .unwrap()
                    .values()
                    .cloned()
                    .collect::<Vec<_>>()
            })
            .map(|m| m["in"].as_u64().unwrap() + m["out"].as_u64().unwrap())
            .sum()
    }

    #[test]
    fn importa_incremental_sem_duplicar_e_consulta_por_hora() {
        let raiz = pasta_temp("incremental");
        let claude = raiz.join(".claude");
        let proj = claude.join("projects").join("p");
        fs::create_dir_all(&proj).unwrap();
        let arq = proj.join("s1.jsonl");
        let owner = r#"{"type":"session-owner","organizationUuid":"org-1"}"#;
        // Duas respostas no MESMO milissegundo: as duas precisam contar.
        let mesmo = "2026-12-05T10:00:00.000Z";
        fs::write(
            &arq,
            format!(
                "{owner}\n{}\n{}\n",
                assistente(mesmo, 100),
                assistente(mesmo, 100)
            ),
        )
        .unwrap();

        let m = Metricas::novo(raiz.join("metricas"));
        m.configurar(0);
        let fontes = Fontes {
            claude: vec![claude.clone()],
            codex: None,
            gemini: None,
        };
        let storage = m.storage().unwrap();
        ingerir_fontes(&m, &storage, &fontes);

        let de = ms_de_iso("2026-12-05T00:00:00Z").unwrap();
        let ate = ms_de_iso("2026-12-06T00:00:00Z").unwrap();
        let v = m.consultar(Provedor::Claude, None, de, ate);
        assert_eq!(v["granularidade"], "hora");
        assert_eq!(total_tokens(&v), 202, "{v}");

        // Linha nova + uma incompleta no fim: entra so' a completa, uma vez.
        let mut f = fs::OpenOptions::new().append(true).open(&arq).unwrap();
        use std::io::Write;
        write!(
            f,
            "{}\n{{\"type\":\"assist",
            assistente("2026-12-05T11:00:00Z", 50)
        )
        .unwrap();
        drop(f);
        ingerir_fontes(&m, &storage, &fontes);
        ingerir_fontes(&m, &storage, &fontes);
        let v = m.consultar(Provedor::Claude, None, de, ate);
        assert_eq!(total_tokens(&v), 253, "{v}");
        let tools: u64 = v["days"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["tools"].as_u64().unwrap())
            .sum();
        assert_eq!(tools, 3);
        assert_eq!(v["sessoes"], 1);

        // Filtro por conta.
        assert_eq!(
            total_tokens(&m.consultar(Provedor::Claude, Some("org-1"), de, ate)),
            253
        );
        assert_eq!(
            total_tokens(&m.consultar(Provedor::Claude, Some("org-2"), de, ate)),
            0
        );
        assert_eq!(
            total_tokens(&m.consultar(Provedor::Claude, Some(""), de, ate)),
            0
        );

        // Persiste entre aberturas (estado + banco).
        m.fechar();
        let m2 = Metricas::novo(raiz.join("metricas"));
        m2.configurar(0);
        let storage2 = m2.storage().unwrap();
        ingerir_fontes(&m2, &storage2, &fontes);
        assert_eq!(
            total_tokens(&m2.consultar(Provedor::Claude, None, de, ate)),
            253
        );
        m2.fechar();
        let _ = fs::remove_dir_all(&raiz);
    }

    #[test]
    fn resumo_entra_so_antes_do_primeiro_transcript_e_sem_conta() {
        let raiz = pasta_temp("resumo");
        let claude = raiz.join(".claude");
        let proj = claude.join("projects").join("p");
        fs::create_dir_all(&proj).unwrap();
        fs::write(
            proj.join("s1.jsonl"),
            format!("{}\n", assistente("2026-12-05T10:00:00Z", 10)),
        )
        .unwrap();
        fs::write(
            claude.join("stats-cache.json"),
            r#"{"lastComputedDate":"2026-12-05","dailyActivity":[
                {"date":"2026-11-01","messageCount":7,"toolCallCount":2,"sessionCount":1},
                {"date":"2026-12-05","messageCount":99,"toolCallCount":99,"sessionCount":9}],
              "modelUsage":{"claude-opus-4-8":{"inputTokens":50,"outputTokens":50}},
              "dailyModelTokens":[{"date":"2026-11-01","tokensByModel":{"claude-opus-4-8":1000}},
                                  {"date":"2026-12-05","tokensByModel":{"claude-opus-4-8":9999}}]}"#,
        )
        .unwrap();
        let m = Metricas::novo(raiz.join("metricas"));
        m.configurar(0);
        let fontes = Fontes {
            claude: vec![claude.clone()],
            codex: None,
            gemini: None,
        };
        ingerir_fontes(&m, &m.storage().unwrap(), &fontes);

        let de = ms_de_iso("2026-10-01T00:00:00Z").unwrap();
        let ate = ms_de_iso("2026-12-31T00:00:00Z").unwrap();
        let todas = m.consultar(Provedor::Claude, None, de, ate);
        // 1000 do resumo (01/11) + 11 do transcript; o resumo de 05/12 fica de fora.
        assert_eq!(total_tokens(&todas), 1011, "{todas}");
        assert_eq!(todas["granularidade"], "dia");
        // O resumo nao tem conta: nao aparece filtrando por uma.
        let uma = m.consultar(Provedor::Claude, Some("org-x"), de, ate);
        assert_eq!(total_tokens(&uma), 0);
        m.fechar();
        let _ = fs::remove_dir_all(&raiz);
    }
}

/// Medicao com os transcripts reais da maquina (nao roda no CI):
/// `cargo test --release medir_com_dados_reais -- --ignored --nocapture`.
#[cfg(test)]
mod medicao {
    use super::*;

    #[test]
    #[ignore]
    fn medir_com_dados_reais() {
        let dir =
            std::env::temp_dir().join(format!("aiusage-metricas-real-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let m = Metricas::novo(dir.clone());
        m.configurar(0);
        let storage = m.storage().unwrap();
        let fontes = Fontes::da_maquina();
        let t = Instant::now();
        ingerir_fontes(&m, &storage, &fontes);
        println!(
            "importacao inicial: {:?} ({} arquivos)",
            t.elapsed(),
            m.total.load(Ordering::Relaxed)
        );
        let t = Instant::now();
        ingerir_fontes(&m, &storage, &fontes);
        println!("importacao incremental (nada mudou): {:?}", t.elapsed());
        let agora = agora_ms();
        for (nome, dias) in [("24h", 1), ("30d", 30), ("1 ano", 365)] {
            for prov in [Provedor::Claude, Provedor::Codex, Provedor::Gemini] {
                let t = Instant::now();
                let v = m.consultar(prov, None, agora - dias * DIA_MS, agora);
                println!(
                    "consulta {nome} {}: {:?} — {} baldes, resumo30 {}",
                    prov.chave(),
                    t.elapsed(),
                    v["days"].as_array().map_or(0, Vec::len),
                    v["resumo30"]
                );
            }
        }
        // Totais de sempre por modelo (Claude), para comparar com a versao antiga.
        let tudo = m.consultar(Provedor::Claude, None, 0, agora);
        let mut por_modelo: BTreeMap<String, (u64, u64)> = BTreeMap::new();
        for d in tudo["days"].as_array().unwrap() {
            for (modelo, t) in d["models"].as_object().unwrap() {
                let acc = por_modelo.entry(modelo.clone()).or_default();
                acc.0 += t["in"].as_u64().unwrap_or(0);
                acc.1 += t["out"].as_u64().unwrap_or(0);
            }
        }
        println!("sessoes: {}", tudo["sessoes"]);
        for (modelo, (i, o)) in por_modelo {
            println!("NOVO {modelo}: {i} in / {o} out");
        }
        println!("disco: {} KB", m.bytes_em_disco() / 1024);
        m.fechar();
        let _ = fs::remove_dir_all(&dir);
    }
}
