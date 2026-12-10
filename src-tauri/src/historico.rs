// Historico de uso persistente (tela "Uso atual"): a % de cada janela (sessao 5h,
// semanal 7d) de cada conta, gravada em disco num banco de series temporais
// embutido (tsink) — sem processo separado. Substitui o antigo anel de 5h em
// memoria, que sumia ao fechar o app.
//
// Modelo:
//   - Uma serie por (conta, janela): metrica `uso_pct`, labels `conta` e `janela`
//     (`sessao` | `semanal`). Timestamps em milissegundos (UTC).
//   - Grava SO' quando o valor muda, mais um "batimento" a cada `BATIMENTO_MS` com o
//     mesmo valor. Ao mudar, grava antes o valor anterior no ultimo instante em que
//     foi visto, para o grafico desenhar o degrau certo (e nao uma rampa entre o
//     ultimo ponto gravado e a mudanca). O batimento permite distinguir "valor
//     parado" de "app fechado": um vao maior que alguns batimentos vira um buraco
//     no grafico.
//   - Retencao configuravel (`config.historico.retencaoDias`, 0 = sem limite): o
//     tsink descarta o que passou da janela na compactacao, e as consultas tambem
//     cortam no limite, para o efeito ser imediato.
//   - A pasta tem um `versao.json` com a versao do formato. Uma versao futura que
//     mude o formato migra os dados no primeiro boot (ver `abrir`); uma versao
//     DESCONHECIDA (app mais velho lendo dados de um mais novo) nao e' tocada — o
//     historico fica desativado em vez de arriscar corromper.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::{json, Value};
use tsink::{
    DataPoint, Label, Row, SeriesMatcher, SeriesSelection, Storage, StorageBuilder,
    TimestampPrecision, WalReplayMode,
};

/// Nome da metrica no tsink.
const METRICA: &str = "uso_pct";
/// Versao do formato gravado em `versao.json`. Suba ao mudar metrica/labels/unidade
/// e escreva a migracao em `migrar`.
const VERSAO_FORMATO: u32 = 1;
/// Arquivo com a versao do formato, dentro da pasta do historico.
const ARQUIVO_VERSAO: &str = "versao.json";
/// Intervalo maximo entre dois pontos gravados de uma serie com valor parado.
pub const BATIMENTO_MS: i64 = 10 * 60 * 1000;
/// Retencao "sem limite": 100 anos (o tsink precisa de uma duracao).
const SEM_LIMITE_DIAS: u64 = 100 * 365;
const DIA_MS: i64 = 24 * 60 * 60 * 1000;

/// Janela de uso: sessao (5h) ou semanal (7d).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Janela {
    Sessao,
    Semanal,
}

impl Janela {
    fn label(self) -> &'static str {
        match self {
            Janela::Sessao => "sessao",
            Janela::Semanal => "semanal",
        }
    }
}

/// O que se sabe da ultima amostra de uma serie, para decidir se grava.
#[derive(Debug, Clone, Copy)]
struct Ultimo {
    valor: f64,
    /// Instante do ultimo ponto gravado.
    gravado_em: i64,
    /// Instante da ultima coleta que viu este valor (>= `gravado_em`).
    visto_em: i64,
}

struct Estado {
    storage: Option<Arc<dyn Storage>>,
    /// Retencao com que o banco foi aberto (0 = sem limite).
    retencao_dias: u32,
    ultimos: HashMap<(String, Janela), Ultimo>,
    /// Motivo de o historico estar indisponivel (falha ao abrir, formato
    /// desconhecido). Exibido nas Configuracoes.
    erro: Option<String>,
}

/// Historico persistente. Abre o banco na primeira `configurar` (no boot).
pub struct Historico {
    dir: PathBuf,
    estado: Mutex<Estado>,
}

impl Historico {
    pub fn novo(dir: PathBuf) -> Self {
        Self {
            dir,
            estado: Mutex::new(Estado {
                storage: None,
                retencao_dias: 0,
                ultimos: HashMap::new(),
                erro: None,
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Estado> {
        self.estado.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn storage(&self) -> Option<Arc<dyn Storage>> {
        self.lock().storage.clone()
    }

    /// Abre o banco (se ainda fechado) ou o reabre quando a retencao muda. Ao
    /// REDUZIR a retencao, apaga na hora o que ficou fora dela. Barato quando nada
    /// mudou.
    pub fn configurar(&self, retencao_dias: u32) {
        let mut estado = self.lock();
        if estado.storage.is_some() && estado.retencao_dias == retencao_dias {
            return;
        }
        let reduziu = estado.storage.is_some()
            && retencao_dias != 0
            && (estado.retencao_dias == 0 || retencao_dias < estado.retencao_dias);
        if let Some(antigo) = estado.storage.take() {
            let _ = antigo.close();
        }
        match abrir(&self.dir, retencao_dias) {
            Ok(storage) => {
                if reduziu {
                    let corte = agora_ms() - i64::from(retencao_dias) * DIA_MS;
                    let selecao = SeriesSelection::new()
                        .with_metric(METRICA)
                        .with_time_range(i64::MIN / 2, corte);
                    let _ = storage.delete_series(&selecao);
                }
                estado.storage = Some(storage);
                estado.retencao_dias = retencao_dias;
                estado.erro = None;
            }
            Err(erro) => {
                estado.erro = Some(erro);
            }
        }
    }

    /// Fecha o banco (saida do app). Idempotente.
    pub fn fechar(&self) {
        if let Some(storage) = self.lock().storage.take() {
            let _ = storage.close();
        }
    }

    pub fn erro(&self) -> Option<String> {
        self.lock().erro.clone()
    }

    /// Registra uma coleta: a % de cada janela por conta (`None` = sem dado). Grava
    /// so' o que mudou ou venceu o batimento (ver o cabecalho do modulo).
    pub fn registrar(&self, agora: i64, valores: &BTreeMap<String, (Option<f64>, Option<f64>)>) {
        let mut estado = self.lock();
        let Some(storage) = estado.storage.clone() else {
            return;
        };
        let mut linhas: Vec<Row> = Vec::new();
        for (conta, (sessao, semanal)) in valores {
            for (janela, valor) in [(Janela::Sessao, *sessao), (Janela::Semanal, *semanal)] {
                let Some(valor) = valor else { continue };
                let chave = (conta.clone(), janela);
                let pontos = pontos_a_gravar(estado.ultimos.get(&chave).copied(), agora, valor);
                for (t, v) in &pontos {
                    linhas.push(linha(conta, janela, *t, *v));
                }
                let anterior = estado.ultimos.get(&chave).copied();
                let gravado_em = if pontos.is_empty() {
                    anterior.map(|u| u.gravado_em).unwrap_or(agora)
                } else {
                    agora
                };
                estado.ultimos.insert(
                    chave,
                    Ultimo {
                        valor,
                        gravado_em,
                        visto_em: agora,
                    },
                );
            }
        }
        drop(estado);
        if !linhas.is_empty() {
            if let Err(erro) = storage.insert_rows(&linhas) {
                self.lock().erro = Some(format!("falha ao gravar o histórico: {erro}"));
            }
        }
    }

    /// Serie de uma conta/janela no intervalo `[de, ate]` (ms), reduzida a cerca de
    /// `pontos` pontos. `vao_ms`: distancia entre dois pontos a partir da qual o
    /// grafico deve "quebrar" a linha (app fechado/sem coleta). Formato:
    /// `[{ "t": <iso>, "pct": <num|null> }, ...]` — `pct: null` marca a quebra.
    pub fn serie(
        &self,
        conta: &str,
        janela: Janela,
        de: i64,
        ate: i64,
        pontos: usize,
        vao_ms: i64,
    ) -> Vec<Value> {
        let (storage, retencao, ultimo) = {
            let estado = self.lock();
            let Some(storage) = estado.storage.clone() else {
                return Vec::new();
            };
            let ultimo = estado.ultimos.get(&(conta.to_string(), janela)).copied();
            (storage, estado.retencao_dias, ultimo)
        };
        let de = if retencao == 0 {
            de
        } else {
            de.max(agora_ms() - i64::from(retencao) * DIA_MS)
        };
        if ate <= de {
            return Vec::new();
        }
        // Busca um pouco antes do inicio para ter o valor vigente em `de` (o ponto
        // anterior pode estar ate' um batimento atras).
        let olhar_antes = vao_ms.max(BATIMENTO_MS);
        let labels = labels(conta, janela);
        let brutos = match storage.select(METRICA, &labels, de - olhar_antes, ate.saturating_add(1))
        {
            Ok(pontos) => pontos,
            Err(_) => return Vec::new(),
        };
        let mut serie: Vec<(i64, f64)> = brutos
            .iter()
            .filter_map(|p| p.value.as_f64().map(|v| (p.timestamp, v)))
            .collect();
        serie.sort_by_key(|(t, _)| *t);
        // Estende ate' a ultima coleta que viu o valor (ainda nao gravada, por nao
        // ter mudado): a linha chega a "agora" em vez de parar no ultimo batimento.
        if let (Some(u), Some(&(t_fim, _))) = (ultimo, serie.last()) {
            if u.visto_em > t_fim && u.visto_em <= ate && u.visto_em - t_fim <= vao_ms {
                serie.push((u.visto_em, u.valor));
            }
        }
        reduzir(&serie, de, ate, pontos, vao_ms)
            .into_iter()
            .map(|(t, v)| json!({ "t": iso(t), "pct": v }))
            .collect()
    }

    /// Apaga todo o historico de uma conta (ex.: troca do grupo de cota do Gemini).
    pub fn apagar_conta(&self, conta: &str) {
        let mut estado = self.lock();
        estado.ultimos.retain(|(c, _), _| c != conta);
        if let Some(storage) = estado.storage.clone() {
            let selecao = SeriesSelection::new()
                .with_metric(METRICA)
                .with_matcher(SeriesMatcher::equal("conta", conta));
            let _ = storage.delete_series(&selecao);
        }
    }

    /// Apaga todo o historico (botao "Apagar histórico" das Configuracoes).
    pub fn apagar_tudo(&self) -> Result<(), String> {
        let mut estado = self.lock();
        estado.ultimos.clear();
        let Some(storage) = estado.storage.clone() else {
            return Ok(());
        };
        storage
            .delete_series(&SeriesSelection::new().with_metric(METRICA))
            .map(|_| ())
            .map_err(|erro| format!("falha ao apagar o histórico: {erro}"))
    }

    /// Espaco ocupado em disco pela pasta do historico, em bytes.
    pub fn bytes_em_disco(&self) -> u64 {
        tamanho_pasta(&self.dir)
    }

    /// Instante (ms) do ponto mais antigo guardado, se houver.
    pub fn mais_antigo(&self) -> Option<i64> {
        let storage = self.storage()?;
        storage
            .select_all(METRICA, i64::MIN / 2, i64::MAX / 2)
            .ok()?
            .iter()
            .filter_map(|(_, pontos)| pontos.iter().map(|p| p.timestamp).min())
            .min()
    }
}

/// Decide o que gravar para uma nova leitura `valor` em `agora`, dado o que se
/// sabe da serie. Ao mudar, grava antes o valor anterior no instante em que foi
/// visto pela ultima vez (degrau), se ele ainda nao estiver gravado ali.
fn pontos_a_gravar(anterior: Option<Ultimo>, agora: i64, valor: f64) -> Vec<(i64, f64)> {
    let Some(u) = anterior else {
        return vec![(agora, valor)];
    };
    let mudou = (u.valor - valor).abs() > 1e-9;
    if !mudou {
        if agora - u.gravado_em >= BATIMENTO_MS {
            return vec![(agora, valor)];
        }
        return Vec::new();
    }
    let mut pontos = Vec::with_capacity(2);
    if u.visto_em > u.gravado_em && u.visto_em < agora {
        pontos.push((u.visto_em, u.valor));
    }
    pontos.push((agora, valor));
    pontos
}

/// Reduz a serie bruta (ordenada) a cerca de `pontos` pontos no intervalo
/// `[de, ate]`, guardando o minimo e o maximo de cada faixa (na ordem em que
/// ocorrem) para nao sumir com picos nem com a queda do reset. O ponto vigente
/// antes de `de` entra preso em `de`. Vaos maiores que `vao_ms` viram `None`.
fn reduzir(
    serie: &[(i64, f64)],
    de: i64,
    ate: i64,
    pontos: usize,
    vao_ms: i64,
) -> Vec<(i64, Option<f64>)> {
    // Valor vigente no inicio: o ultimo ponto antes de `de`, se perto o bastante.
    let mut dentro: Vec<(i64, f64)> = Vec::new();
    if let Some(&(t, v)) = serie.iter().rev().find(|(t, _)| *t < de) {
        let primeiro_dentro = serie.iter().find(|(t, _)| *t >= de).map(|(t, _)| *t);
        let perto = primeiro_dentro.map_or(de - t <= vao_ms, |p| p - t <= vao_ms);
        if perto {
            dentro.push((de, v));
        }
    }
    dentro.extend(serie.iter().copied().filter(|(t, _)| *t >= de && *t <= ate));
    if dentro.is_empty() {
        return Vec::new();
    }

    let faixas = (pontos / 2).max(1) as i64;
    let largura = ((ate - de) / faixas).max(1);
    let mut saida: Vec<(i64, Option<f64>)> = Vec::new();
    let mut i = 0;
    let mut anterior_t: Option<i64> = None;
    while i < dentro.len() {
        let faixa = (dentro[i].0 - de) / largura;
        let mut j = i;
        let (mut min_i, mut max_i) = (i, i);
        let mut quebra = false;
        while j < dentro.len() && (dentro[j].0 - de) / largura == faixa {
            if j > i && dentro[j].0 - dentro[j - 1].0 > vao_ms {
                quebra = true;
                break;
            }
            if dentro[j].1 < dentro[min_i].1 {
                min_i = j;
            }
            if dentro[j].1 > dentro[max_i].1 {
                max_i = j;
            }
            j += 1;
        }
        if let Some(t_ant) = anterior_t {
            if dentro[i].0 - t_ant > vao_ms {
                saida.push((t_ant + 1, None));
            }
        }
        // Primeiro, min, max e ultimo da faixa (sem repetir), na ordem temporal:
        // preserva as bordas para a linha ligar certo com a faixa vizinha.
        let mut idx = vec![i, min_i, max_i, j - 1];
        idx.sort_unstable();
        idx.dedup();
        for k in idx {
            saida.push((dentro[k].0, Some(dentro[k].1)));
        }
        anterior_t = Some(dentro[j - 1].0);
        i = j;
        // Com `quebra`, o laco seguinte recomeca no ponto apos o vao (mesma faixa)
        // e o teste de vao acima insere a quebra antes dele.
        let _ = quebra;
    }
    saida
}

/// Abre (ou cria) o banco na pasta, conferindo/migrando a versao do formato.
fn abrir(dir: &Path, retencao_dias: u32) -> Result<Arc<dyn Storage>, String> {
    let (storage, versao) = abrir_tsink(
        dir,
        retencao_dias,
        TimestampPrecision::Milliseconds,
        VERSAO_FORMATO,
    )?;
    if let Some(v) = versao {
        migrar(&storage, v)?;
    }
    Ok(storage)
}

/// Abre (ou cria) um banco tsink na pasta, conferindo a versao do formato em
/// `versao.json` (compartilhado pelo historico de uso e pelas metricas dos
/// dashboards). Um formato MAIS NOVO que `formato` (app mais velho lendo dados de
/// um mais novo) e' recusado sem tocar nos dados. Devolve tambem a versao que
/// estava gravada antes (`None` = pasta nova), para quem chama migrar.
pub(crate) fn abrir_tsink(
    dir: &Path,
    retencao_dias: u32,
    precisao: TimestampPrecision,
    formato: u32,
) -> Result<(Arc<dyn Storage>, Option<u32>), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("falha ao criar a pasta do banco: {e}"))?;
    let arquivo = dir.join(ARQUIVO_VERSAO);
    let versao = ler_versao(&arquivo);
    if let Some(v) = versao.filter(|v| *v > formato) {
        return Err(format!(
            "os dados foram gravados por uma versão mais nova do app (formato {v}); atualize o app para usá-los"
        ));
    }
    let dias = if retencao_dias == 0 {
        SEM_LIMITE_DIAS
    } else {
        u64::from(retencao_dias)
    };
    let storage = StorageBuilder::new()
        .with_data_path(dir)
        .with_timestamp_precision(precisao)
        .with_retention(Duration::from_secs(dias * 24 * 60 * 60))
        // Um arquivo truncado por queda de energia nao deve derrubar o banco
        // inteiro: descarta o trecho corrompido do WAL e segue.
        .with_wal_replay_mode(WalReplayMode::Salvage)
        // Particoes de 1 dia: poucas gravacoes por hora, menos arquivos pequenos.
        .with_partition_duration(Duration::from_secs(24 * 60 * 60))
        // Um app de bandeja grava pouco: um escritor basta (o padrao e' um por CPU).
        .with_max_writers(1)
        .build()
        .map_err(|e| format!("falha ao abrir o banco: {e}"))?;
    if versao != Some(formato) {
        let conteudo = json!({ "formato": formato }).to_string();
        std::fs::write(&arquivo, conteudo)
            .map_err(|e| format!("falha ao gravar a versão do banco: {e}"))?;
    }
    Ok((storage, versao))
}

fn ler_versao(arquivo: &Path) -> Option<u32> {
    let texto = std::fs::read_to_string(arquivo).ok()?;
    let valor: Value = serde_json::from_str(&texto).ok()?;
    valor.get("formato")?.as_u64().map(|v| v as u32)
}

/// Migra os dados de um formato antigo para `VERSAO_FORMATO`. Hoje so' existe o
/// formato 1; cada formato novo ganha um passo aqui (`de -> de + 1`).
fn migrar(_storage: &Arc<dyn Storage>, de: u32) -> Result<(), String> {
    let mut versao = de;
    while versao < VERSAO_FORMATO {
        // Exemplo de um passo futuro:
        // 1 => { reescrever as series no formato 2 }
        versao += 1;
    }
    Ok(())
}

fn labels(conta: &str, janela: Janela) -> Vec<Label> {
    vec![
        Label::new("conta", conta),
        Label::new("janela", janela.label()),
    ]
}

fn linha(conta: &str, janela: Janela, t: i64, v: f64) -> Row {
    Row::with_labels(METRICA, labels(conta, janela), DataPoint::new(t, v))
}

pub fn agora_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn iso(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|d| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
        .unwrap_or_default()
}

pub(crate) fn tamanho_pasta(dir: &Path) -> u64 {
    let Ok(entradas) = std::fs::read_dir(dir) else {
        return 0;
    };
    entradas
        .flatten()
        .map(|e| match e.metadata() {
            Ok(m) if m.is_dir() => tamanho_pasta(&e.path()),
            Ok(m) => m.len(),
            Err(_) => 0,
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pasta_temp(nome: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("aiusage-hist-{nome}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn valores(
        conta: &str,
        sessao: f64,
        semanal: f64,
    ) -> BTreeMap<String, (Option<f64>, Option<f64>)> {
        BTreeMap::from([(conta.to_string(), (Some(sessao), Some(semanal)))])
    }

    #[test]
    fn grava_so_mudancas_e_batimento() {
        let u = |valor, gravado_em, visto_em| {
            Some(Ultimo {
                valor,
                gravado_em,
                visto_em,
            })
        };
        assert_eq!(pontos_a_gravar(None, 100, 5.0), vec![(100, 5.0)]);
        // Mesmo valor, antes do batimento: nada.
        assert!(pontos_a_gravar(u(5.0, 100, 200), 300, 5.0).is_empty());
        // Mesmo valor, venceu o batimento: grava.
        assert_eq!(
            pontos_a_gravar(u(5.0, 0, 200), BATIMENTO_MS, 5.0),
            vec![(BATIMENTO_MS, 5.0)]
        );
        // Mudou: grava o degrau (valor anterior no ultimo "visto") e o novo.
        assert_eq!(
            pontos_a_gravar(u(5.0, 100, 200), 300, 7.0),
            vec![(200, 5.0), (300, 7.0)]
        );
        // Mudou logo apos gravar: sem degrau repetido.
        assert_eq!(
            pontos_a_gravar(u(5.0, 200, 200), 300, 7.0),
            vec![(300, 7.0)]
        );
    }

    #[test]
    fn reduz_preservando_picos_e_quebrando_vaos() {
        let serie: Vec<(i64, f64)> = (0..1000)
            .map(|i| (i * 10, if i == 500 { 99.0 } else { 1.0 }))
            .collect();
        let r = reduzir(&serie, 0, 9990, 20, 1000);
        assert!(r.len() <= 4 * 10 + 2);
        assert!(
            r.iter().any(|(_, v)| *v == Some(99.0)),
            "o pico precisa sobreviver"
        );
        // Um vao grande vira quebra (None).
        let com_vao = vec![(0, 1.0), (10, 1.0), (5000, 2.0), (5010, 2.0)];
        let r = reduzir(&com_vao, 0, 6000, 200, 100);
        assert!(r.iter().any(|(_, v)| v.is_none()));
    }

    #[test]
    fn persiste_entre_aberturas_e_apaga() {
        let dir = pasta_temp("persiste");
        let agora = agora_ms();
        {
            let h = Historico::novo(dir.clone());
            h.configurar(365);
            assert!(h.erro().is_none(), "{:?}", h.erro());
            h.registrar(agora - 60_000, &valores("claude:a", 10.0, 20.0));
            h.registrar(agora, &valores("claude:a", 12.0, 20.0));
            h.fechar();
        }
        let h = Historico::novo(dir.clone());
        h.configurar(365);
        let s = h.serie(
            "claude:a",
            Janela::Sessao,
            agora - 3_600_000,
            agora + 1,
            100,
            BATIMENTO_MS * 3,
        );
        let valores_lidos: Vec<f64> = s.iter().filter_map(|p| p["pct"].as_f64()).collect();
        assert!(
            valores_lidos.contains(&10.0) && valores_lidos.contains(&12.0),
            "{s:?}"
        );
        assert_eq!(ler_versao(&dir.join(ARQUIVO_VERSAO)), Some(VERSAO_FORMATO));

        h.apagar_conta("claude:a");
        let s = h.serie(
            "claude:a",
            Janela::Sessao,
            agora - 3_600_000,
            agora + 1,
            100,
            BATIMENTO_MS * 3,
        );
        assert!(s.is_empty(), "{s:?}");
        h.fechar();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reduzir_retencao_apaga_o_que_ficou_de_fora() {
        let dir = pasta_temp("retencao");
        let agora = agora_ms();
        let h = Historico::novo(dir.clone());
        h.configurar(365);
        h.registrar(agora - 10 * DIA_MS, &valores("codex:a", 1.0, 2.0));
        h.registrar(agora, &valores("codex:a", 3.0, 4.0));
        assert!(h.mais_antigo().unwrap() <= agora - 10 * DIA_MS);
        h.configurar(5);
        let antigo = h.mais_antigo().expect("o ponto recente continua");
        assert!(
            antigo > agora - 5 * DIA_MS,
            "o ponto de 10 dias atras devia ter sido apagado"
        );
        h.fechar();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recusa_formato_mais_novo() {
        let dir = pasta_temp("formato");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(ARQUIVO_VERSAO), r#"{"formato":999}"#).unwrap();
        let h = Historico::novo(dir.clone());
        h.configurar(30);
        assert!(h.erro().is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
