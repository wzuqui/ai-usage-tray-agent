// Aba "Histórico" das Configurações: liga/desliga a gravação do histórico de uso,
// a retenção (por quantos dias guardar) e o "Apagar histórico"; e a retenção das
// métricas dos Dashboards, com o "Reimportar". Usa comandos próprios
// (`get_historico`, `set_historico`, `limpar_historico`, `reimportar_metricas`), fora do
// auto-save geral do painel: reduzir a retenção e apagar pedem confirmação antes.
import { confirmar } from "./confirmar";
import { invoke } from "./ipc";

interface HistoricoEstado {
  gravar: boolean;
  retencaoDias: number;
  bytes: number;
  maisAntigo: string | null;
  erro: string | null;
  retencaoDashboardsDias: number;
  bytesDashboards: number;
  importacao: { concluida: boolean; rodando: boolean; feitos: number; total: number };
  erroDashboards: string | null;
}

let atual: HistoricoEstado | null = null;

const $ = <T extends HTMLElement = HTMLElement>(id: string): T => document.getElementById(id) as T;

function fmtBytes(n: number): string {
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(0)} KB`;
  return `${(n / (1024 * 1024)).toFixed(1).replace(".", ",")} MB`;
}

const rotuloRetencao = (dias: number): string =>
  dias === 0 ? "sem limite" : dias % 365 === 0 ? `${dias / 365} ${dias === 365 ? "ano" : "anos"}` : `${dias} dias`;

function preenche(e: HistoricoEstado): void {
  atual = e;
  $<HTMLInputElement>("set-histGravar").checked = e.gravar;
  const sel = $<HTMLSelectElement>("set-histRetencao");
  const valor = String(e.retencaoDias);
  // Retenção editada à mão no config.json, fora da lista: entra como opção.
  if (![...sel.options].some((o) => o.value === valor)) {
    sel.add(new Option(rotuloRetencao(e.retencaoDias), valor));
  }
  sel.value = valor;
  const desde = e.maisAntigo
    ? ` · desde ${new Date(e.maisAntigo).toLocaleDateString("pt-BR")}`
    : " · vazio";
  $("set-histInfo").textContent = `Ocupa ${fmtBytes(e.bytes)} em disco${desde}.`;
  const erro = $("set-histErro");
  erro.hidden = !e.erro;
  erro.textContent = e.erro ?? "";

  const dias = $<HTMLInputElement>("set-histDashDias");
  if (document.activeElement !== dias) dias.value = String(e.retencaoDashboardsDias);
  const imp = e.importacao;
  const andamento = imp.rodando || !imp.concluida
    ? ` · importando ${imp.total ? Math.floor((imp.feitos / imp.total) * 100) : 0}%`
    : "";
  $("set-histDashInfo").textContent = `Ocupa ${fmtBytes(e.bytesDashboards)} em disco${andamento}.`;
  const erroDash = $("set-histDashErro");
  erroDash.hidden = !e.erroDashboards;
  erroDash.textContent = e.erroDashboards ?? "";
}

export async function loadHistoricoConfig(): Promise<void> {
  try {
    preenche(await invoke<HistoricoEstado>("get_historico"));
  } catch (e) {
    $("set-histInfo").textContent = "Falha ao ler o histórico: " + (e instanceof Error ? e.message : String(e));
  }
}

async function grava(gravar: boolean, retencaoDias: number, retencaoDashboardsDias?: number): Promise<void> {
  try {
    preenche(await invoke<HistoricoEstado>("set_historico", { gravar, retencaoDias, retencaoDashboardsDias }));
  } catch (e) {
    if (atual) preenche(atual);
    $("set-histInfo").textContent = "Falha ao salvar: " + (e instanceof Error ? e.message : String(e));
  }
}

/// Reduzir a retenção apaga dados: 0 é "sem limite" (o maior de todos).
const reduz = (de: number, para: number): boolean => para !== 0 && (de === 0 || para < de);

export function initHistoricoConfig(): void {
  // Os campos desta aba não entram no auto-save geral (`#settings-form`).
  $("set-historico").addEventListener("change", (e) => e.stopPropagation());

  $<HTMLInputElement>("set-histGravar").addEventListener("change", (e) => {
    const gravar = (e.target as HTMLInputElement).checked;
    void grava(gravar, atual?.retencaoDias ?? 365);
  });

  const sel = $<HTMLSelectElement>("set-histRetencao");
  sel.addEventListener("change", async () => {
    const para = Number(sel.value);
    const de = atual?.retencaoDias ?? 365;
    if (reduz(de, para)) {
      const ok = await confirmar({
        titulo: "Reduzir o tempo de histórico?",
        corpoHtml: `O histórico com mais de <b>${rotuloRetencao(para)}</b> será <b>apagado agora</b> e não poderá ser recuperado.`,
        confirmar: "Reduzir e apagar",
      });
      if (!ok) {
        sel.value = String(de);
        return;
      }
    }
    void grava(atual?.gravar ?? true, para);
  });

  // Métricas dos Dashboards: campo em dias, 0 = sem limite. Grava ao sair do
  // campo (ou Enter), não a cada tecla.
  const dashDias = $<HTMLInputElement>("set-histDashDias");
  dashDias.addEventListener("change", async () => {
    const de = atual?.retencaoDashboardsDias ?? 365;
    const lido = Math.round(Number(dashDias.value));
    if (!Number.isFinite(lido) || lido < 0 || dashDias.value.trim() === "") {
      dashDias.value = String(de);
      return;
    }
    const para = Math.min(3650, lido);
    dashDias.value = String(para);
    if (para === de) return;
    if (reduz(de, para)) {
      const ok = await confirmar({
        titulo: "Reduzir o tempo das métricas?",
        corpoHtml: `As métricas dos Dashboards com mais de <b>${rotuloRetencao(para)}</b> serão <b>apagadas agora</b> e não poderão ser recuperadas.`,
        confirmar: "Reduzir e apagar",
      });
      if (!ok) {
        dashDias.value = String(de);
        return;
      }
    }
    void grava(atual?.gravar ?? true, atual?.retencaoDias ?? 365, para);
  });

  $("set-histReimportar").addEventListener("click", async () => {
    const ok = await confirmar({
      titulo: "Reimportar as métricas?",
      corpoHtml: "As métricas dos Dashboards são apagadas e contadas de novo dos transcripts que ainda existem na máquina. <b>O que os CLIs já apagaram (ex.: transcripts antigos do Claude) não volta.</b>",
      confirmar: "Reimportar",
    });
    if (!ok) return;
    try {
      preenche(await invoke<HistoricoEstado>("reimportar_metricas"));
    } catch (e) {
      $("set-histDashInfo").textContent = "Falha ao reimportar: " + (e instanceof Error ? e.message : String(e));
    }
  });

  $("set-histLimpar").addEventListener("click", async () => {
    const ok = await confirmar({
      titulo: "Apagar todo o histórico?",
      corpoHtml: "Os gráficos da tela \"Uso atual\" recomeçam do zero. <b>Isso não pode ser desfeito.</b>",
      confirmar: "Apagar",
    });
    if (!ok) return;
    try {
      preenche(await invoke<HistoricoEstado>("limpar_historico"));
    } catch (e) {
      $("set-histInfo").textContent = "Falha ao apagar: " + (e instanceof Error ? e.message : String(e));
    }
  });
}
