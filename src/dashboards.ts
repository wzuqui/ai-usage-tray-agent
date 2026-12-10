// Tela Dashboards: junta os dashboards locais do Claude Code, Codex CLI e Gemini
// CLI numa página só. No topo, um card por provedor com o resumo dos últimos 30
// dias (tokens, % do total, mensagens, sessões e modelo mais usado); abaixo, uma
// seção por provedor com o dashboard completo dele (abas, período e seletor de
// conta próprios — ver createLocalDashboard em dashboard.ts).
//
// Os cards se alimentam do evento EVENTO_RESUMO que cada dashboard publica ao
// carregar, então refletem a conta escolhida em cada seção. Clicar num card leva
// até a seção dele. Cada seção pode ser recolhida; a escolha fica no
// localStorage (por navegador, no modo web).
import { initCodexDashboard, loadCodexDashboard } from "./codex-dashboard";
import { abbr, EVENTO_RESUMO, initDashboard, loadDashboard, type DetalheResumo, type ResumoDashboard } from "./dashboard";
import { initGeminiDashboard, loadGeminiDashboard } from "./gemini-dashboard";
import { escapeHtml } from "./usage-format";

interface Provedor {
  id: string;
  nome: string;
  sub: string;
  init: () => void;
  load: () => Promise<void>;
}

const PROVEDORES: Provedor[] = [
  { id: "claude", nome: "Claude", sub: "Claude Code", init: initDashboard, load: loadDashboard },
  { id: "codex", nome: "Codex", sub: "Codex CLI", init: initCodexDashboard, load: loadCodexDashboard },
  { id: "gemini", nome: "Gemini", sub: "Gemini CLI", init: initGeminiDashboard, load: loadGeminiDashboard },
];

const CHAVE_RECOLHIDAS = "aiusage.dashboards.recolhidas";

/// Último resumo de cada provedor: `undefined` = ainda carregando; `null` = erro.
const resumos = new Map<string, ResumoDashboard | null>();
const erros = new Map<string, string>();
let iniciado = false;

const int = (n: number) => n.toLocaleString("pt-BR");

function lerRecolhidas(): Set<string> {
  try {
    const v = JSON.parse(localStorage.getItem(CHAVE_RECOLHIDAS) ?? "[]");
    return new Set(Array.isArray(v) ? v.filter((x) => typeof x === "string") : []);
  } catch {
    return new Set();
  }
}

function gravarRecolhidas(ids: Set<string>): void {
  try {
    localStorage.setItem(CHAVE_RECOLHIDAS, JSON.stringify([...ids]));
  } catch {
    // Sem localStorage (modo privado etc.): a escolha só não persiste.
  }
}

function secao(id: string): HTMLElement {
  return document.getElementById("dash-" + id) as HTMLElement;
}

function setRecolhida(id: string, recolhida: boolean): void {
  const sec = secao(id);
  sec.classList.toggle("recolhida", recolhida);
  const btn = sec.querySelector<HTMLButtonElement>(".dash-sec-recolher")!;
  const nome = PROVEDORES.find((p) => p.id === id)?.nome ?? id;
  btn.setAttribute("aria-expanded", String(!recolhida));
  btn.setAttribute("aria-label", (recolhida ? "Expandir " : "Recolher ") + nome);
  btn.title = recolhida ? "Expandir" : "Recolher";
}

function chipConta(r: ResumoDashboard): string {
  if (r.conta) return r.conta;
  if (r.contas >= 2) return r.contas + " contas";
  return "";
}

function renderCards(): void {
  const total = PROVEDORES.reduce((s, p) => s + (resumos.get(p.id)?.tokens ?? 0), 0);
  const carregando = PROVEDORES.some((p) => !resumos.has(p.id));
  const totalEl = document.getElementById("dashs-total") as HTMLElement;
  totalEl.innerHTML = carregando && total === 0
    ? ""
    : "Últimos 30 dias · <b>" + abbr(total) + " tokens</b> no total";

  (document.getElementById("dashs-cards") as HTMLElement).innerHTML = PROVEDORES.map((p) => {
    const r = resumos.get(p.id);
    const head = '<span class="dashs-card-head"><span class="dash-cor" aria-hidden="true"></span>' +
      '<span class="dashs-card-nome">' + p.nome + '</span><span class="dashs-card-sub">' + p.sub + "</span>";
    let corpo: string;
    if (r === undefined) {
      corpo = head + '</span><span class="dashs-card-nota">' + (erros.has(p.id) ? "Sem dados" : "Carregando…") + "</span>";
    } else if (r === null) {
      corpo = head + '</span><span class="dashs-card-nota" title="' + escapeHtml(erros.get(p.id) ?? "") + '">Sem dados</span>';
    } else {
      const pct = total > 0 ? (r.tokens / total) * 100 : 0;
      const chip = chipConta(r);
      corpo = head + (chip ? '<span class="dashs-chip">' + escapeHtml(chip) + "</span>" : "") + "</span>" +
        '<span class="dashs-card-val"><span class="dashs-card-num">' + abbr(r.tokens) + "</span>" +
        '<span class="dashs-card-sub">tokens · ' + pct.toFixed(1) + "% do total</span></span>" +
        (r.cache ? '<span class="dashs-card-sub">+ ' + abbr(r.cache) + " de cache (lido e criado)</span>" : "") +
        '<span class="dashs-barra"><span style="width:' + pct.toFixed(1) + '%"></span></span>' +
        '<span class="dashs-card-sub">' + int(r.mensagens) + " mensagens · " + int(r.sessoes) + " sessões" +
        (r.modelo ? " · top: " + escapeHtml(r.modelo) : "") + "</span>";
    }
    return '<button type="button" class="dashs-card" data-prov="' + p.id + '" title="Ir para ' + p.nome + '">' + corpo + "</button>";
  }).join("");

  // Resumo de uma linha no cabeçalho de cada seção (aparece só recolhida).
  for (const p of PROVEDORES) {
    const r = resumos.get(p.id);
    const alvo = document.getElementById("dash-" + p.id + "-resumo");
    if (alvo) alvo.textContent = r ? "· " + abbr(r.tokens) + " tokens em 30 dias" : "";
  }
}

function aoResumo(e: Event): void {
  const d = (e as CustomEvent<DetalheResumo>).detail;
  resumos.set(d.prov, d.resumo);
  if (d.erro) erros.set(d.prov, d.erro); else erros.delete(d.prov);
  renderCards();
}

/// Liga a tela (uma vez) e inicializa os três dashboards; nas visitas seguintes
/// só recarrega os dados.
export function initDashboards(): void {
  if (iniciado) { void loadDashboards(); return; }
  iniciado = true;

  window.addEventListener(EVENTO_RESUMO, aoResumo);

  const recolhidas = lerRecolhidas();
  for (const p of PROVEDORES) {
    setRecolhida(p.id, recolhidas.has(p.id));
    secao(p.id).querySelector<HTMLButtonElement>(".dash-sec-recolher")!.onclick = () => {
      const agora = !secao(p.id).classList.contains("recolhida");
      setRecolhida(p.id, agora);
      if (agora) recolhidas.add(p.id); else recolhidas.delete(p.id);
      gravarRecolhidas(recolhidas);
    };
  }

  (document.getElementById("dashs-cards") as HTMLElement).onclick = (e) => {
    const card = (e.target as HTMLElement).closest<HTMLElement>(".dashs-card");
    const id = card?.dataset.prov;
    if (!id) return;
    if (secao(id).classList.contains("recolhida")) {
      setRecolhida(id, false);
      recolhidas.delete(id);
      gravarRecolhidas(recolhidas);
    }
    secao(id).scrollIntoView({ behavior: "smooth", block: "start" });
  };

  renderCards();
  for (const p of PROVEDORES) p.init();
}

/// Recarrega os três dashboards (ex.: ao reabrir a janela).
export async function loadDashboards(): Promise<void> {
  await Promise.all(PROVEDORES.map((p) => p.load()));
}
