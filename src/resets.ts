// Tela "Resets": visão somente leitura dos resets bônus (banked / promocionais)
// disponíveis nas contas conectadas. Mostra apenas provedores/contas que possuem
// resets ativos, ordenados pelo vencimento mais próximo, com contagem regressiva
// ao vivo e atualização automática a partir do cache do backend.
import { invoke } from "./ipc";
import { escapeHtml, fmtExact, fmtRemaining, iconProvider } from "./usage-format";

export interface ResetBonus {
  id: string;
  provedor: string;
  chaveConta: string;
  rotuloConta?: string | null;
  titulo: string;
  descricao?: string | null;
  tipo?: string | null;
  status: string;
  concedidoEm?: string | null;
  expiraEm?: string | null;
}

export interface ResetsSnapshot {
  atualizadoEm: string | null;
  diasAviso: number;
  totalDisponiveis: number;
  resets: ResetBonus[];
}

const NOMES: Record<string, string> = {
  claude: "Claude",
  codex: "Codex",
  gemini: "Gemini",
};

let DATA: ResetsSnapshot | null = null;
let initialized = false;
let loading = false;
let lastSig = "";
let tickCount = 0;
/// Só no `npm run tauri dev`: substitui o snapshot pelo cenário `Simular: resets`.
/// Nulo no build de release (o Vite descarta o ramo `import.meta.env.DEV`).
let simula: ((dados: ResetsSnapshot) => ResetsSnapshot) | null = null;

const el = (id: string): HTMLElement => document.getElementById(id) as HTMLElement;
const isActive = (): boolean => !!el("view-resets")?.classList.contains("on");

/// Atualiza o badge numérico do item "Resets" na sidebar (oculto quando 0).
export function updateResetsBadge(total: number): void {
  const item = document.querySelector<HTMLElement>('.nav-item[data-view="resets"]');
  const badge = document.getElementById("nav-resets-badge");
  if (!item || !badge) return;
  const n = Math.max(0, Math.floor(total));
  item.classList.toggle("has-resets", n > 0);
  badge.textContent = n > 0 ? String(n) : "";
  if (n > 0) {
    const label = n === 1 ? "1 reset bônus disponível" : `${n} resets bônus disponíveis`;
    badge.setAttribute("aria-label", label);
    item.title = label;
  } else {
    badge.removeAttribute("aria-label");
    item.removeAttribute("title");
  }
}

/// Formata tempo restante para expiração de reset bônus (nunca mostra "resetando…").
export function fmtExpiryRemaining(iso: string, nowMs = Date.now()): { text: string; ms: number } {
  const ms = new Date(iso).getTime() - nowMs;
  if (Number.isNaN(ms)) return { text: "—", ms: Number.NaN };
  if (ms <= 0) return { text: "Expirado", ms };
  const text = fmtRemaining(iso);
  return text === "resetando…" ? { text: "Expirado", ms: 0 } : { text, ms };
}

function fmtFresh(iso: string): string {
  const s = Math.floor((Date.now() - new Date(iso).getTime()) / 1000);
  if (Number.isNaN(s)) return "";
  if (s < 2) return "Atualizado agora";
  if (s < 60) return `Atualizado há ${s}s`;
  const m = Math.floor(s / 60);
  if (m < 60) return `Atualizado há ${m}min`;
  const h = Math.floor(m / 60);
  if (h < 24) return `Atualizado há ${h}h`;
  return `Atualizado há ${Math.floor(h / 24)}d`;
}

function fmtShortDate(iso: string): string {
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return "—";
  return d.toLocaleDateString("pt-BR", { day: "2-digit", month: "2-digit", year: "numeric" });
}

function urgenciaPorMs(ms: number, diasAviso: number): string {
  if (Number.isNaN(ms)) return "";
  if (ms <= 24 * 3600 * 1000) return "urgent";
  if (ms <= Math.max(1, diasAviso) * 86400 * 1000) return "warn";
  return "";
}

function renderCard(r: ResetBonus, diasAviso: number): string {
  const nome = NOMES[r.provedor] ?? r.provedor;
  const conta = r.rotuloConta ? `<span class="reset-conta">${escapeHtml(r.rotuloConta)}</span>` : "";
  let urg = "";
  let pill = `<span class="reset-pill">Sem expiração</span>`;
  if (r.expiraEm) {
    const exp = fmtExpiryRemaining(r.expiraEm);
    urg = urgenciaPorMs(exp.ms, diasAviso);
    const texto = exp.ms <= 0 ? "Expirado" : `Vence em ${exp.text}`;
    pill = `<span class="reset-pill${urg ? " " + urg : ""}" data-reset-exp="${escapeHtml(r.expiraEm)}">${escapeHtml(texto)}</span>`;
  }
  const desc = r.descricao ? `<div class="reset-desc">${escapeHtml(r.descricao)}</div>` : "";
  const metaPartes: string[] = [];
  if (r.expiraEm) {
    metaPartes.push(`<span><span class="ur-k">Expira:</span> <span class="u-time">${escapeHtml(fmtExact(r.expiraEm))}</span></span>`);
  }
  if (r.concedidoEm) {
    metaPartes.push(`<span><span class="ur-k">Recebido em</span> ${escapeHtml(fmtShortDate(r.concedidoEm))}</span>`);
  }
  const meta = metaPartes.length
    ? `<div class="reset-meta">${metaPartes.join('<span class="ur-dot" aria-hidden="true"></span>')}</div>`
    : "";

  return `<article class="reset-card${urg ? " " + urg : ""}">
    <div class="reset-head">
      <div class="reset-prov">${iconProvider(r.provedor)}<span class="reset-prov-name">${escapeHtml(nome)}</span>${conta}</div>
      ${pill}
    </div>
    <div class="reset-title">${escapeHtml(r.titulo)}</div>
    ${desc}
    ${meta}
  </article>`;
}

function render(): void {
  if (!DATA) return;
  updateResetsBadge(DATA.totalDisponiveis);

  const sub = el("resets-sub");
  sub.textContent = DATA.atualizadoEm ? fmtFresh(DATA.atualizadoEm) : "Aguardando coleta…";

  const sig = JSON.stringify({
    dia: new Date().toDateString(),
    diasAviso: DATA.diasAviso,
    resets: DATA.resets,
  });
  if (sig === lastSig) return;
  lastSig = sig;

  const list = el("resets-list");
  if (!DATA.resets.length) {
    list.innerHTML = `<div class="panel reset-empty">Nenhum reset bônus disponível no momento.</div>`;
    return;
  }
  list.innerHTML = DATA.resets.map((r) => renderCard(r, DATA!.diasAviso)).join("");
}

function tick(): void {
  if (!DATA) return;
  if (DATA.atualizadoEm) {
    el("resets-sub").textContent = fmtFresh(DATA.atualizadoEm);
  }
  const dias = DATA.diasAviso;
  const nowMs = Date.now();
  el("resets-list").querySelectorAll<HTMLElement>("[data-reset-exp]").forEach((node) => {
    const iso = node.dataset.resetExp;
    if (!iso) return;
    const exp = fmtExpiryRemaining(iso, nowMs);
    node.textContent = exp.ms <= 0 ? "Expirado" : `Vence em ${exp.text}`;
    const urg = urgenciaPorMs(exp.ms, dias);
    node.classList.toggle("warn", urg === "warn");
    node.classList.toggle("urgent", urg === "urgent");
    const card = node.closest<HTMLElement>(".reset-card");
    if (card) {
      card.classList.toggle("warn", urg === "warn");
      card.classList.toggle("urgent", urg === "urgent");
    }
  });
}

export async function loadResets(): Promise<void> {
  if (loading) return;
  loading = true;
  try {
    DATA = await invoke<ResetsSnapshot>("get_resets");
    if (simula) DATA = simula(DATA);
    el("resets-foot").textContent = "";
  } catch (e) {
    el("resets-foot").textContent =
      "Falha ao carregar resets: " + (e instanceof Error ? e.message : String(e));
    return;
  } finally {
    loading = false;
  }
  render();
}

export function initResets(): void {
  if (initialized) {
    void loadResets();
    return;
  }
  initialized = true;
  window.setInterval(() => {
    if (!isActive()) return;
    tick();
    if (++tickCount % 3 === 0) void loadResets();
  }, 1000);
  if (import.meta.env.DEV) {
    window.addEventListener("aiusage:sim-changed", () => {
      lastSig = "";
      void loadResets();
    });
    void import("./usage-sim").then((sim) => {
      simula = sim.aplicaResets;
      lastSig = "";
      void loadResets();
    });
  } else {
    void loadResets();
  }
}
