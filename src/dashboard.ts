// Dashboards locais de uso (Claude Code, Codex CLI e Gemini CLI), via IPC
// (`get_stats` / `get_codex_local_stats` / `get_gemini_stats`). O backend conta os
// transcripts locais num banco de métricas (metricas.rs) e devolve o período
// pedido já somado, por hora (até 2 dias) ou por dia. Os três vivem como seções da tela Dashboards (ver
// dashboards.ts) e têm as mesmas abas (Visão Geral, Modelos, Ferramentas,
// Projetos) e, com 2 ou mais contas no provedor, o seletor de conta.
// A fábrica `createLocalDashboard` concentra toda a lógica de cards, heatmap,
// gráfico empilhado de modelos, rankings e range personalizado; cada provedor só
// instancia com seu prefixo de IDs, comando IPC e formatador de nomes de modelo.
import { animaTrocaDeAba } from "./anima";
import { invoke } from "./ipc";
import { escapeHtml } from "./usage-format";
import { criaSeletorConta, rotuloConta, TODAS, type ContaOpcao, type SeletorConta } from "./conta-select";
import { CUSTOM_LABEL, dkey, dayLabel, normalizeRange, placeFixed, setOn } from "./chart-utils";

interface ModelTotals {
  in: number;
  out: number;
  cacheRead: number;
  cacheCreate: number;
}
interface ProjStats {
  msgs: number;
  /// Entrada + saída.
  tokens: number;
  /// Cache lido + criado.
  cache?: number;
}
/// Um balde do período: `date` = "AAAA-MM-DD" (por dia) ou "AAAA-MM-DDTHH" (por hora).
interface DayStats {
  date: string;
  msgs: number;
  userMsgs: number;
  tools: number;
  sessions: number;
  models: Record<string, ModelTotals>;
  toolsByName?: Record<string, number>;
  projects?: Record<string, ProjStats>;
}
interface Importacao {
  concluida: boolean;
  rodando: boolean;
  feitos: number;
  total: number;
}
interface Stats {
  generatedAt: string;
  granularidade: "hora" | "dia";
  de: number;
  ate: number;
  days: DayStats[];
  sessoes: number;
  /// Inícios de sessão por hora do dia (0–23, fuso local), no período.
  sessoesPorHora: number[];
  /// Totais dos últimos 30 dias (cards da tela Dashboards), independentes do período.
  resumo30: { tokens: number; cache?: number; mensagens: number; sessoes: number; modelo: string | null };
  importacao: Importacao;
  erro?: string | null;
  error?: string;
  /// Contas do seletor e a chave da que foi usada (`null` = todas). Só nos
  /// provedores com várias contas (Claude e Codex).
  contas?: ContaOpcao[];
  conta?: string | null;
}
interface ModelTotal {
  model: string;
  name: string;
  in: number;
  out: number;
  cacheRead: number;
  cacheCreate: number;
  total: number;
}
interface ChartSeries {
  date: string;
  /// Linhas do tooltip; `det` = detalhamento (entrada/saída e cache) do modelo.
  rows: { name: string; color: string; val: number; det?: string }[];
}
/// Um pedaço da barra empilhada: cor, opacidade (o cache usa tons mais claros
/// da cor do modelo) e valor.
interface Segmento {
  cor: string;
  opac: number;
  val: number;
}

/// Opacidade de cada parte de um modelo no modo "Por modelo": entrada + saída
/// sólida na base, cache criado e cache lido em tons mais claros por cima.
const OPAC_IO = 1, OPAC_CRIADO = 0.62, OPAC_LIDO = 0.34;

/// Resumo dos últimos 30 dias de um provedor, para os cards do topo da tela
/// Dashboards. Respeita a conta escolhida na seção (o pedido ao backend já vem
/// filtrado por ela), mas não o período: os cards comparam sempre 30 dias.
export interface ResumoDashboard {
  /// Entrada + saída.
  tokens: number;
  /// Cache lido + criado.
  cache: number;
  mensagens: number;
  sessoes: number;
  modelo: string | null;
  /// Quantas contas o provedor tem (0 quando não há seletor).
  contas: number;
  /// Rótulo da conta escolhida no seletor; `null` = todas.
  conta: string | null;
}

/// Evento publicado no `window` a cada carga de um dashboard, com o resumo ou o
/// erro. A tela Dashboards escuta para montar os cards sem importar os módulos de
/// cada provedor (que já a importariam de volta).
export const EVENTO_RESUMO = "aiusage:dash-resumo";
export interface DetalheResumo {
  prov: string;
  resumo: ResumoDashboard | null;
  erro?: string;
}

export interface LocalDashboardOptions {
  /** Prefixo dos IDs internos ("" para Claude, "gemini-" para Gemini). */
  prefix: string;
  /** Identificador do provedor no evento de resumo ("claude", "codex", "gemini"). */
  prov: string;
  /** ID da `<section class="dash-sec">` do provedor (ex.: "dash-claude"). */
  secId: string;
  /** Comando IPC que devolve o payload `Stats`. */
  cmd: string;
  /** Se mostra o seletor de conta (IDs `<prefix>dash-conta*`); o comando recebe `conta`. */
  contas: boolean;
  /** Mensagem exibida quando não há dados nas abas de ranking. */
  emptyNote: string;
  /** Formatador amigável do identificador do modelo. */
  friendlyModel: (model: string) => string;
}

export interface LocalDashboardController {
  init: () => void;
  load: () => Promise<void>;
}

// Paleta categórica de matizes distintos (azul, terracota, verde, roxo, âmbar,
// ciano, rosa, cinza) — antes era um degradê de azul, com pouco contraste entre
// modelos adjacentes no gráfico empilhado.
const PALETTE = ["#4c8dff", "#e0816f", "#7fc99a", "#c9a0f0", "#e6c34a", "#5bd1d4", "#f08fb0", "#9aa0a6"];

const HORA_MS = 3_600_000;
const DIA_MS = 24 * HORA_MS;
/// Preferências do gráfico da aba Modelos (valem para os três provedores):
/// "Incluir cache" (padrão: sim) e o agrupamento ("modelo" ou "tipo").
const CHAVE_CACHE = "dashboards.incluirCache";
const CHAVE_AGRUPAR = "dashboards.agrupar";

/// Tipos de token do modo "Por tipo", na ordem da pilha (de baixo para cima).
const TIPOS: { chave: keyof ModelTotals; nome: string; cor: string; cache: boolean }[] = [
  { chave: "in", nome: "Entrada", cor: "#4c8dff", cache: false },
  { chave: "out", nome: "Saída", cor: "#7fc99a", cache: false },
  { chave: "cacheCreate", nome: "Cache criado", cor: "#e6c34a", cache: true },
  { chave: "cacheRead", nome: "Cache lido", cor: "#c9a0f0", cache: true },
];

/// Date → "AAAA-MM-DDTHH" (balde por hora, fuso local).
const hkey = (d: Date): string => dkey(d) + "T" + String(d.getHours()).padStart(2, "0");

/// Rótulo de um balde: "5 de dez." ou "5 de dez. 14h".
function bucketLabel(key: string): string {
  return key.length > 10 ? dayLabel(key.slice(0, 10)) + " " + Number(key.slice(11, 13)) + "h" : dayLabel(key);
}

/// Junta os baldes por hora em baldes por dia (heatmap, dias ativos, sequências).
function porDia(days: DayStats[]): DayStats[] {
  if (!days.some((d) => d.date.length > 10)) return days;
  const m = new Map<string, DayStats>();
  for (const d of days) {
    const k = d.date.slice(0, 10);
    const a = m.get(k);
    if (!a) { m.set(k, { ...d, date: k, models: { ...d.models } }); continue; }
    a.msgs += d.msgs; a.userMsgs += d.userMsgs; a.tools += d.tools; a.sessions += d.sessions;
    for (const [mod, v] of Object.entries(d.models)) {
      const t = (a.models[mod] = { ...(a.models[mod] ?? { in: 0, out: 0, cacheRead: 0, cacheCreate: 0 }) });
      t.in += v.in; t.out += v.out; t.cacheRead += v.cacheRead; t.cacheCreate += v.cacheCreate;
    }
  }
  return [...m.values()];
}

/// "AAAA-MM-DDTHH:MM" (datetime-local) → "DD/MM HH:MM".
function fmtDataHora(v: string): string {
  const [d, h] = v.split("T");
  const [, m, dd] = d.split("-");
  return dd + "/" + m + (h ? " " + h : "");
}

export function abbr(n: number): string {
  if (n >= 1e9) return (n / 1e9).toFixed(1) + "B";
  if (n >= 1e6) return (n / 1e6).toFixed(1) + "M";
  if (n >= 1e3) return (n / 1e3).toFixed(1) + "k";
  return String(Math.round(n));
}
const int = (n: number) => n.toLocaleString("pt-BR");

function streaks(days: DayStats[]): { current: number; longest: number } {
  const active = new Set(days.filter((d) => d.msgs > 0 || d.sessions > 0).map((d) => d.date));
  let longest = 0, run = 0;
  // Meio-dia local (como heatmap/gráfico) para evitar o off-by-one de parsear
  // "YYYY-MM-DD" como meia-noite UTC em fusos negativos.
  const today = new Date(dkey(new Date()) + "T12:00:00");
  for (let d = new Date((days[0]?.date ?? dkey(today)) + "T12:00:00"); d <= today; d.setDate(d.getDate() + 1)) {
    if (active.has(dkey(d))) { run++; longest = Math.max(longest, run); } else run = 0;
  }
  // sequência atual: termina hoje (ou ontem, se hoje ainda sem uso)
  let current = 0;
  const probe = new Date();
  if (!active.has(dkey(probe))) probe.setDate(probe.getDate() - 1);
  while (active.has(dkey(probe))) { current++; probe.setDate(probe.getDate() - 1); }
  return { current, longest };
}

function heatColor(v: number, max: number): string {
  if (!v) return "#2e2d29";
  const steps = ["#1d3a6e", "#24509e", "#2f6fed", "#5b8df2", "#86abf6"];
  const idx = Math.min(steps.length - 1, Math.floor((v / max) * steps.length));
  return steps[idx];
}

/// Parte o rótulo ao meio para o corte no meio do nome. Quem corta é o CSS (ver
/// .rlabel): as duas metades encolhem juntas conforme a largura disponível, então
/// sobra mais ou menos a mesma quantidade de texto dos dois lados — alargar a
/// janela revela mais caracteres, sem re-renderizar. Cabendo inteiro, as metades
/// ficam coladas e não há reticências.
function labelParts(label: string): string {
  const cut = Math.ceil(label.length / 2);
  return '<span class="lhead">' + escapeHtml(label.slice(0, cut)) + '</span>' +
    '<span class="ltail"><span>' + escapeHtml(label.slice(cut)) + "</span></span>";
}

// Uma linha do ranking horizontal (rótulo · barra proporcional · valor).
function rankRow(label: string, val: number, max: number, i: number, valText: string): string {
  const pct = ((val / max) * 100).toFixed(1);
  const color = PALETTE[i % PALETTE.length];
  return '<div class="rrow"><div class="rlabel" title="' + escapeHtml(label) + '">' + labelParts(label) +
    '</div><div class="rbar"><span style="width:' + pct + "%;background:" + color + '"></span></div>' +
    '<div class="rval">' + valText + "</div></div>";
}

export function createLocalDashboard(opts: LocalDashboardOptions): LocalDashboardController {
  const p = opts.prefix;
  let DATA: Stats | null = null;
  let range = "30";
  let customFrom = "";
  let customTo = "";
  let customOpen = false; // popover de datas aberto (independe do range aplicado)
  let tab = "geral";
  let incluirCache = localStorage.getItem(CHAVE_CACHE) !== "0";
  let agrupar: "modelo" | "tipo" = localStorage.getItem(CHAVE_AGRUPAR) === "tipo" ? "tipo" : "modelo";
  let recarga: number | undefined;
  let CHART_SERIES: ChartSeries[] = [];
  let initialized = false;
  /// Conta mostrada (`TODAS` = todas). Começa em todas.
  let conta = TODAS;
  let seletor: SeletorConta | null = null;
  /// A resposta só vale se ainda for a do pedido mais recente (ver Dashboard Codex).
  let loadSeq = 0;

  const byId = (id: string): HTMLElement => document.getElementById(id) as HTMLElement;
  const el = (id: string): HTMLElement => byId(p + id);
  const painelDash = (): HTMLElement =>
    document.querySelector("#" + opts.secId + " > .panel") as HTMLElement;

  function customRange(): { from: string; to: string } {
    return normalizeRange(customFrom, customTo);
  }

  /// Período pedido ao backend, em ms. Presets em dias contam o dia de hoje
  /// inteiro (7d = hoje e os 6 dias antes); 24h = as últimas 24 horas.
  function periodo(): { de: number; ate: number } {
    const agora = Date.now();
    if (range === "custom") {
      const { from, to } = customRange();
      const de = from ? new Date(from).getTime() : 0;
      const ate = to ? new Date(to).getTime() + 59_999 : agora;
      return { de: Math.min(de, ate), ate };
    }
    if (range === "24h") return { de: agora - DIA_MS, ate: agora };
    if (range === "tudo") return { de: 0, ate: agora };
    const ini = new Date();
    ini.setHours(0, 0, 0, 0);
    ini.setDate(ini.getDate() - (Number(range) - 1));
    return { de: ini.getTime(), ate: agora };
  }

  /// Tokens de um modelo no gráfico: entrada + saída, mais o cache se marcado.
  const tokensDe = (v: ModelTotals): number =>
    v.in + v.out + (incluirCache ? v.cacheRead + v.cacheCreate : 0);

  function modelTotals(days: DayStats[]): ModelTotal[] {
    const totals: Record<string, ModelTotals> = {};
    for (const d of days) for (const [m, v] of Object.entries(d.models)) {
      const t = (totals[m] ??= { in: 0, out: 0, cacheRead: 0, cacheCreate: 0 });
      t.in += v.in; t.out += v.out; t.cacheRead += v.cacheRead; t.cacheCreate += v.cacheCreate;
    }
    return Object.entries(totals)
      .map(([model, v]) => ({
        model, name: opts.friendlyModel(model), in: v.in, out: v.out,
        cacheRead: v.cacheRead, cacheCreate: v.cacheCreate, total: tokensDe(v),
      }))
      .sort((a, b) => b.total - a.total);
  }

  function renderCards(days: DayStats[]): void {
    // Os cards contam entrada + saída (sem cache), como os cards do topo.
    const models = modelTotals(days).map((m) => ({ ...m, total: m.in + m.out })).sort((a, b) => b.total - a.total);
    const totalTokens = models.reduce((s, m) => s + m.total, 0);
    const totalCache = models.reduce((s, m) => s + m.cacheRead + m.cacheCreate, 0);
    const diarios = porDia(days);
    const activeDays = diarios.filter((d) => d.msgs > 0 || d.sessions > 0).length;
    const st = streaks(diarios);
    const horas = DATA!.sessoesPorHora ?? [];
    const maxHora = Math.max(0, ...horas);
    const peak = maxHora > 0 ? horas.indexOf(maxHora) + "h" : "–";
    const cards: [string, string][] = [
      ["Sessões", int(DATA!.sessoes ?? 0)],
      ["Mensagens", int(days.reduce((s, d) => s + d.msgs, 0))],
      ["Total de tokens", abbr(totalTokens) + (totalCache ? ' <span class="sub">+ ' + abbr(totalCache) + " de cache</span>" : "")],
      ["Dias ativos", int(activeDays)],
      ["Sequência atual", st.current + "d"],
      ["Maior sequência", st.longest + "d"],
      ["Horário de pico", peak],
      ["Modelo favorito", escapeHtml(models[0]?.name ?? "–")],
    ];
    el("cards").innerHTML = cards
      .map(([l, v]) => '<div class="card"><div class="lbl">' + l + '</div><div class="val">' + v + "</div></div>")
      .join("");
  }

  function renderHeat(baldes: DayStats[]): void {
    const days = porDia(baldes);
    const byDate = new Map(days.map((d) => [d.date, d]));
    const max = Math.max(1, ...days.map((d) => d.msgs));
    const end = new Date(dkey(new Date()) + "T12:00:00"); // hoje ao meio-dia: garante a célula do dia atual
    // Quantas semanas cabem na largura com células de ~22px (+3px de vão): a altura
    // da grade é fixa (7 linhas, ver .heat no CSS), então as colunas se ajustam à
    // largura e as células ficam quase quadradas em qualquer janela. Semanas sem
    // dados ficam vazias à esquerda, como no app oficial. Sem medida (aba ainda
    // escondida), cai nas 26 semanas de antes.
    const largura = el("heat").clientWidth;
    const MIN_WEEKS = largura ? Math.max(5, Math.floor((largura + 3) / 25)) : 26;
    const first = new Date((days[0]?.date ?? dkey(end)) + "T12:00:00");
    const minStart = new Date(end);
    minStart.setDate(minStart.getDate() - (MIN_WEEKS * 7 - 1));
    const start = first < minStart ? first : minStart;
    start.setDate(start.getDate() - start.getDay()); // alinhar no domingo
    const cells: string[] = [];
    for (let d = new Date(start); d <= end; d.setDate(d.getDate() + 1)) {
      const key = dkey(d);
      const data = byDate.get(key);
      const v = data ? data.msgs : 0;
      cells.push('<div class="cell" style="background:' + heatColor(v, max) + '" data-tip="' +
        dayLabel(key) + " — " + int(v) + '"></div>');
    }
    el("heat").innerHTML = cells.join("");
  }

  function renderChart(days: DayStats[]): void {
    const models = modelTotals(days);
    const color = new Map(models.map((m, i) => [m.model, PALETTE[i % PALETTE.length]]));
    const tipos = TIPOS.filter((t) => incluirCache || !t.cache);
    /// Pedaços da barra de um balde, de baixo para cima. "Por modelo": o modelo
    /// que mais gastou fica na base; cada modelo é entrada + saída (sólido) e,
    /// com o cache, cache criado e cache lido em tons mais claros da mesma cor.
    const segmentos = (ms: Record<string, ModelTotals>): Segmento[] => {
      if (agrupar === "tipo") {
        return tipos.map((t) => ({ cor: t.cor, opac: 1, val: Object.values(ms).reduce((s, v) => s + v[t.chave], 0) }));
      }
      const out: Segmento[] = [];
      for (const m of models) {
        const v = ms[m.model];
        if (!v) continue;
        const cor = color.get(m.model) ?? "#6e7681";
        out.push({ cor, opac: OPAC_IO, val: v.in + v.out });
        if (incluirCache) {
          out.push({ cor, opac: OPAC_CRIADO, val: v.cacheCreate });
          out.push({ cor, opac: OPAC_LIDO, val: v.cacheRead });
        }
      }
      return out;
    };
    // Largura do viewBox = largura real do contêiner (a aba já está visível neste
    // ponto), com altura fixa: o gráfico não cresce junto com a janela e a seção
    // mantém a altura fixa da tela Dashboards (ver .dash-sec no CSS).
    const W = Math.max(480, Math.round(el("chart").clientWidth || 820)), H = 240, padL = 52, padB = 26, padT = 10;
    // Eixo X: todo o período pedido, uma barra por hora ou por dia. "Tudo" começa
    // no primeiro balde com dados (o período vai da época até agora).
    const porHora = DATA!.granularidade === "hora";
    const series: { date: string; models: Record<string, ModelTotals> }[] = [];
    const byDate = new Map(days.map((d) => [d.date, d]));
    const de = Math.max(DATA!.de, days.length && range === "tudo" ? new Date(days[0].date.slice(0, 10) + "T00:00:00").getTime() : DATA!.de);
    const fim = new Date(DATA!.ate);
    if (porHora) {
      const d = new Date(de);
      d.setMinutes(0, 0, 0);
      for (; d <= fim; d.setTime(d.getTime() + HORA_MS)) {
        const key = hkey(d);
        if (series[series.length - 1]?.date !== key) series.push({ date: key, models: byDate.get(key)?.models ?? {} });
      }
    } else {
      const d = new Date(de);
      d.setHours(12, 0, 0, 0);
      fim.setHours(12, 0, 0, 0);
      for (; d <= fim; d.setDate(d.getDate() + 1)) {
        const key = dkey(d);
        series.push({ date: key, models: byDate.get(key)?.models ?? {} });
      }
    }
    if (!series.length) series.push({ date: porHora ? hkey(fim) : dkey(fim), models: {} });
    const dayTotal = (s: { models: Record<string, ModelTotals> }) =>
      segmentos(s.models).reduce((t, g) => t + g.val, 0);
    const maxY = Math.max(1, ...series.map(dayTotal));
    const innerW = W - padL - 8;
    const step = innerW / series.length;
    const bw = Math.max(2, Math.min(22, step - 3));
    let axis = "", bars = "", bands = "";

    CHART_SERIES = series.map((s) => {
      if (agrupar === "tipo") {
        const g = segmentos(s.models);
        return { date: s.date, rows: tipos.map((t, i) => ({ name: t.nome, color: t.cor, val: g[i].val })).filter((r) => r.val > 0) };
      }
      const rows = Object.entries(s.models)
        .map(([m, v]) => ({
          name: opts.friendlyModel(m),
          color: color.get(m) ?? "#6e7681",
          val: tokensDe(v),
          det: abbr(v.in) + " in · " + abbr(v.out) + " out · " + abbr(v.cacheRead) + " cache lido · " + abbr(v.cacheCreate) + " cache criado",
        }))
        .filter((r) => r.val > 0)
        .sort((a, b) => b.val - a.val);
      return { date: s.date, rows };
    });

    // eixo Y (4 ticks)
    for (let t = 1; t <= 4; t++) {
      const v = (maxY / 4) * t;
      const y = H - padB - (v / maxY) * (H - padB - padT);
      axis += '<text x="' + (padL - 8) + '" y="' + (y + 4) + '" text-anchor="end">' + abbr(v) + "</text>";
      axis += '<line x1="' + padL + '" x2="' + W + '" y1="' + y + '" y2="' + y + '" stroke="#34322d" stroke-width="1"/>';
    }
    series.forEach((s, i) => {
      let y = H - padB;
      const x = padL + i * step + (step - bw) / 2;
      for (const g of segmentos(s.models)) {
        if (!g.val) continue;
        const h = (g.val / maxY) * (H - padB - padT);
        y -= h;
        bars += '<rect x="' + x + '" y="' + y + '" width="' + bw + '" height="' + h + '" rx="1.5" fill="' + g.cor + '"' +
          (g.opac < 1 ? ' fill-opacity="' + g.opac + '"' : "") + "/>";
      }
      if (dayTotal(s) > 0) {
        bands += '<rect class="band" data-i="' + i + '" x="' + (padL + i * step) + '" y="' + padT +
          '" width="' + step + '" height="' + (H - padT - padB) + '" fill="transparent"/>';
      }
    });
    // eixo X (~6 labels)
    const every = Math.max(1, Math.floor(series.length / 6));
    series.forEach((s, i) => {
      if (i % every !== 0) return;
      const rot = porHora ? (s.date.endsWith("T00") || i === 0 ? bucketLabel(s.date) : Number(s.date.slice(11)) + "h") : dayLabel(s.date);
      axis += '<text x="' + (padL + i * step) + '" y="' + (H - 8) + '">' + rot + "</text>";
    });

    const svgId = p + "chartsvg";
    const hlId = p + "hl";
    el("chart").innerHTML =
      '<svg id="' + svgId + '" viewBox="0 0 ' + W + " " + H + '" style="width:100%;margin-top:14px">' +
      axis + '<rect id="' + hlId + '" fill="rgba(255,255,255,0.06)" rx="3" visibility="hidden"/>' + bars + bands + "</svg>";

    const svg = byId(svgId);
    const hl = byId(hlId);
    const tip = byId("tip");
    svg.addEventListener("mousemove", (e) => {
      const band = (e.target as HTMLElement).closest(".band");
      if (!band) { tip.classList.add("hide"); hl.setAttribute("visibility", "hidden"); return; }
      const i = Number((band as HTMLElement).dataset.i);
      const s = CHART_SERIES[i];
      hl.setAttribute("x", band.getAttribute("x")!);
      hl.setAttribute("y", band.getAttribute("y")!);
      hl.setAttribute("width", band.getAttribute("width")!);
      hl.setAttribute("height", band.getAttribute("height")!);
      hl.setAttribute("visibility", "visible");
      tip.innerHTML = '<div class="th">' + bucketLabel(s.date) + "</div>" +
        s.rows.map((r) => '<div class="tr"><span class="dot" style="background:' + r.color + '"></span>' +
          escapeHtml(r.name) + "<b>" + abbr(r.val) + "</b></div>" +
          (r.det ? '<div class="tr-det">' + r.det + "</div>" : "")).join("");
      tip.classList.remove("hide");
      placeFixed(tip, e.clientX, e.clientY);
    });
    svg.addEventListener("mouseleave", () => { tip.classList.add("hide"); hl.setAttribute("visibility", "hidden"); });

    const linha = (cor: string, nome: string, detalhe: string, pct: number) =>
      '<div class="lrow"><div class="dot" style="background:' + cor + '"></div>' +
      "<div>" + escapeHtml(nome) + "</div>" +
      '<div class="io">' + detalhe + "</div>" +
      '<div class="pct">' + (pct * 100).toFixed(1) + "%</div></div>";
    if (agrupar === "tipo") {
      const tot = Object.fromEntries(tipos.map((t) => [t.chave, models.reduce((s, m) => s + m[t.chave], 0)]));
      const grand = Object.values(tot).reduce((a, b) => a + b, 0) || 1;
      el("legend").innerHTML = tipos.map((t) => linha(t.cor, t.nome, abbr(tot[t.chave]), tot[t.chave] / grand)).join("");
    } else {
      // A legenda mostra sempre o cache (lido e criado), mesmo fora da soma.
      const grand = models.reduce((s, m) => s + m.total, 0) || 1;
      const chave = incluirCache
        ? '<div class="legend-tons"><span><i style="opacity:' + OPAC_IO + '"></i>Entrada + saída</span>' +
          '<span><i style="opacity:' + OPAC_CRIADO + '"></i>Cache criado</span>' +
          '<span><i style="opacity:' + OPAC_LIDO + '"></i>Cache lido</span></div>'
        : "";
      el("legend").innerHTML = chave + models.map((m) => linha(
        color.get(m.model) ?? "#6e7681", m.name,
        abbr(m.in) + " in · " + abbr(m.out) + " out · " + abbr(m.cacheRead) + " cache lido · " + abbr(m.cacheCreate) + " cache criado",
        m.total / grand,
      )).join("");
    }
  }

  function setCustomOpen(open: boolean): void {
    customOpen = open;
    el("range-custom").classList.toggle("hide", !open);
  }

  const emptyHtml = '<div class="rank-empty">' + escapeHtml(opts.emptyNote) + "</div>";

  function renderTools(days: DayStats[]): void {
    const totals: Record<string, number> = {};
    for (const d of days) for (const [name, c] of Object.entries(d.toolsByName ?? {})) totals[name] = (totals[name] ?? 0) + c;
    const rows = Object.entries(totals).sort((a, b) => b[1] - a[1]);
    const max = Math.max(1, ...rows.map((r) => r[1]));
    el("tools-rank").innerHTML = rows.length
      ? rows.map(([name, c], i) => rankRow(name, c, max, i, int(c))).join("")
      : emptyHtml;
  }

  function renderProjects(days: DayStats[]): void {
    const totals: Record<string, ProjStats> = {};
    for (const d of days) for (const [name, v] of Object.entries(d.projects ?? {})) {
      const acc = (totals[name] ??= { msgs: 0, tokens: 0, cache: 0 });
      acc.msgs += v.msgs; acc.tokens += v.tokens; acc.cache = (acc.cache ?? 0) + (v.cache ?? 0);
    }
    // Ordena e dimensiona a barra pelo que o gráfico mostra (com ou sem cache).
    const peso = (v: ProjStats) => v.tokens + (incluirCache ? v.cache ?? 0 : 0);
    const rows = Object.entries(totals).sort((a, b) => peso(b[1]) - peso(a[1]));
    const max = Math.max(1, ...rows.map((r) => peso(r[1])));
    el("proj-rank").innerHTML = rows.length
      ? rows.map(([name, v], i) => rankRow(name, peso(v), max, i,
        abbr(v.tokens) + (v.cache ? " + " + abbr(v.cache) + " cache" : "") + " · " + int(v.msgs) + " msgs")).join("")
      : emptyHtml;
  }

  function render(): void {
    if (!DATA) return;
    el("range-custom").classList.toggle("hide", !customOpen);
    const days = DATA.days;
    el("view-geral").classList.toggle("hide", tab !== "geral");
    el("view-modelos").classList.toggle("hide", tab !== "modelos");
    el("view-ferramentas").classList.toggle("hide", tab !== "ferramentas");
    el("view-projetos").classList.toggle("hide", tab !== "projetos");
    if (tab === "geral") { renderCards(days); renderHeat(days); }
    else if (tab === "modelos") renderChart(days);
    else if (tab === "ferramentas") renderTools(days);
    else if (tab === "projetos") renderProjects(days);
    const imp = DATA.importacao;
    const importando = imp && !imp.concluida
      ? " · Importando o histórico dos transcripts… " + (imp.total ? Math.floor((imp.feitos / imp.total) * 100) : 0) + "%"
      : "";
    el("foot").textContent = "Atualizado " + new Date(DATA.generatedAt).toLocaleTimeString("pt-BR") + importando +
      (DATA.erro ? " · " + DATA.erro : "");
  }

  function publicaResumo(resumo: ResumoDashboard | null, erro?: string): void {
    const detail: DetalheResumo = { prov: opts.prov, resumo, erro };
    window.dispatchEvent(new CustomEvent(EVENTO_RESUMO, { detail }));
  }

  function resumo30(dados: Stats): ResumoDashboard {
    const contas = dados.contas ?? [];
    const escolhida = dados.conta ? contas.find((c) => c.chave === dados.conta) : undefined;
    const r = dados.resumo30;
    return {
      tokens: r?.tokens ?? 0,
      cache: r?.cache ?? 0,
      mensagens: r?.mensagens ?? 0,
      sessoes: r?.sessoes ?? 0,
      modelo: r?.modelo ? opts.friendlyModel(r.modelo) : null,
      contas: contas.length,
      conta: escolhida ? rotuloConta(escolhida) : null,
    };
  }

  async function load(): Promise<void> {
    const seq = ++loadSeq;
    window.clearTimeout(recarga);
    if (!DATA) el("foot").textContent = "Carregando…";
    let dados: Stats;
    try {
      const { de, ate } = periodo();
      dados = await invoke<Stats>(opts.cmd, opts.contas ? { conta, de, ate } : { de, ate });
    } catch (e) {
      if (seq !== loadSeq) return;
      const msg = e instanceof Error ? e.message : String(e);
      el("foot").textContent = "Falha ao carregar dados: " + msg;
      publicaResumo(null, msg);
      return;
    }
    if (seq !== loadSeq) return;
    DATA = dados;
    if (seletor && DATA.contas) {
      // A conta pedida pode ter sido removida: vale a que o backend usou.
      conta = DATA.conta ?? TODAS;
      seletor.render(DATA.contas, DATA.conta ?? null);
    }
    if (DATA.error) {
      el("foot").textContent = "Erro: " + DATA.error;
      publicaResumo(null, DATA.error);
      return;
    }
    publicaResumo(resumo30(DATA));
    render();
    // Importação inicial em andamento (logo após a atualização): recarrega até
    // terminar, para os números irem aparecendo.
    if (DATA.importacao && !DATA.importacao.concluida) {
      recarga = window.setTimeout(() => {
        if (document.getElementById(opts.secId)?.offsetParent) void load();
      }, 3000);
    }
  }

  function prefillCustomInputs(): void {
    const from = el("range-from") as HTMLInputElement;
    const to = el("range-to") as HTMLInputElement;
    const local = (d: Date) => dkey(d) + "T" + String(d.getHours()).padStart(2, "0") + ":" + String(d.getMinutes()).padStart(2, "0");
    const agora = new Date();
    from.max = to.max = local(agora);
    if (!to.value) to.value = local(agora);
    if (!from.value) {
      const d = new Date();
      d.setHours(0, 0, 0, 0);
      d.setDate(d.getDate() - 6);
      from.value = local(d);
    }
  }

  function updateApplyState(): void {
    const from = el("range-from") as HTMLInputElement;
    const to = el("range-to") as HTMLInputElement;
    (el("range-apply") as HTMLButtonElement).disabled = !(from.value && to.value);
  }

  function trocaAba(nova: string, alvo: EventTarget | null): void {
    if (nova === tab) return;
    animaTrocaDeAba(painelDash(), () => {
      tab = nova;
      setOn(".tabs", alvo);
      render();
    }, el("view-" + nova));
  }

  function init(): void {
    if (initialized) { void load(); return; }
    initialized = true;

    el("tab-geral").onclick = (e) => trocaAba("geral", e.target);
    el("tab-modelos").onclick = (e) => trocaAba("modelos", e.target);
    el("tab-ferramentas").onclick = (e) => trocaAba("ferramentas", e.target);
    el("tab-projetos").onclick = (e) => trocaAba("projetos", e.target);
    if (opts.contas) {
      seletor = criaSeletorConta(p + "dash-", (chave) => {
        conta = chave;
        void load();
      });
    }

    const rangesBar = document.querySelector("#" + opts.secId + " .ranges") as HTMLElement;
    const customBtn = rangesBar.querySelector('button[data-r="custom"]') as HTMLButtonElement;

    rangesBar.querySelectorAll(":scope > button[data-r]").forEach((b) =>
      (b as HTMLButtonElement).onclick = () => {
        const r = (b as HTMLElement).dataset.r!;
        // "Personalizado" só abre/fecha o popover; o filtro só vale ao "Aplicar".
        if (r === "custom") {
          prefillCustomInputs();
          updateApplyState();
          setCustomOpen(!customOpen);
          return;
        }
        if (r === range) return;
        range = r;
        customBtn.textContent = CUSTOM_LABEL;
        setOn(".ranges", b);
        setCustomOpen(false);
        void load();
      });

    const from = el("range-from") as HTMLInputElement;
    const to = el("range-to") as HTMLInputElement;
    from.oninput = updateApplyState;
    to.oninput = updateApplyState;

    (el("range-apply") as HTMLButtonElement).onclick = () => {
      if (!(from.value && to.value)) return;
      customFrom = from.value;
      customTo = to.value;
      range = "custom";
      const { from: f, to: t } = customRange();
      customBtn.textContent = fmtDataHora(f) + " – " + fmtDataHora(t);
      setOn(".ranges", customBtn);
      setCustomOpen(false);
      void load();
    };

    document.addEventListener("mousedown", (e) => {
      if (!customOpen) return;
      const t = e.target as Node;
      const pop = el("range-custom");
      if (pop.contains(t) || customBtn.contains(t)) return;
      setCustomOpen(false);
    });
    document.addEventListener("keydown", (e) => {
      if (e.key === "Escape" && customOpen) setCustomOpen(false);
    });

    // Opções do gráfico (Por modelo / Por tipo; Com cache / Sem cache).
    const botoesOpcao = document.querySelectorAll<HTMLButtonElement>("#" + opts.secId + " .dash-grafico-opcoes button");
    const marcaOpcoes = () => botoesOpcao.forEach((b) => b.classList.toggle("on",
      b.dataset.g ? b.dataset.g === agrupar : (b.dataset.c === "sim") === incluirCache));
    marcaOpcoes();
    botoesOpcao.forEach((b) => (b.onclick = () => {
      if (b.dataset.g) {
        agrupar = b.dataset.g === "tipo" ? "tipo" : "modelo";
        localStorage.setItem(CHAVE_AGRUPAR, agrupar);
      } else {
        incluirCache = b.dataset.c === "sim";
        localStorage.setItem(CHAVE_CACHE, incluirCache ? "1" : "0");
      }
      marcaOpcoes();
      render();
    }));

    const heat = el("heat");
    const pill = byId("pill");
    heat.addEventListener("mousemove", (e) => {
      const t = (e.target as HTMLElement).closest(".cell") as HTMLElement | null;
      if (!t) { pill.classList.add("hide"); return; }
      pill.textContent = t.dataset.tip ?? "";
      pill.classList.remove("hide");
      placeFixed(pill, e.clientX, e.clientY);
    });
    heat.addEventListener("mouseleave", () => pill.classList.add("hide"));

    void load();
  }

  return { init, load };
}

function friendlyClaude(model: string): string {
  // Ids novos: claude-opus-4-8 → "Opus 4.8".
  let m = model.match(/claude-(opus|sonnet|haiku)-(\d+)-(\d+)/);
  if (m) {
    const fam = m[1][0].toUpperCase() + m[1].slice(1);
    return fam + " " + m[2] + "." + m[3];
  }
  // Ids antigos: claude-3-5-sonnet-… → "Sonnet 3.5".
  m = model.match(/claude-(\d+)-(\d+)-(opus|sonnet|haiku)/);
  if (m) {
    const fam = m[3][0].toUpperCase() + m[3].slice(1);
    return fam + " " + m[1] + "." + m[2];
  }
  return model;
}

const claudeDashboard = createLocalDashboard({
  prefix: "",
  prov: "claude",
  secId: "dash-claude",
  cmd: "get_stats",
  contas: true,
  emptyNote: "Sem dados no período.",
  friendlyModel: friendlyClaude,
});

/// Busca os dados pelo IPC e re-renderiza. Barata em chamadas repetidas (o
/// backend consulta o banco de métricas), então pode ser chamada ao reabrir a view.
export const loadDashboard = claudeDashboard.load;

/// Liga os eventos da view do dashboard (uma vez) e dispara o primeiro load.
export const initDashboard = claudeDashboard.init;
