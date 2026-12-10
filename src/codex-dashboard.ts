// Dashboard de uso local do Codex CLI, renderizado a partir dos rollouts em
// `~/.codex/sessions/` via comando IPC `get_codex_local_stats`. Mesma estrutura do
// Dashboard Claude e do Gemini (Visão Geral, Modelos, Ferramentas, Projetos), com
// o seletor de conta quando há 2 ou mais contas do Codex.
import { createLocalDashboard } from "./dashboard";

function friendlyCodex(model: string): string {
  return model.replace(/^gpt-/, "GPT-").replace(/^codex-/, "Codex ");
}

const codexDashboard = createLocalDashboard({
  prefix: "codexl-",
  prov: "codex",
  secId: "dash-codex",
  cmd: "get_codex_local_stats",
  contas: true,
  emptyNote: "Sem dados no período (esta visão usa os rollouts locais do Codex CLI).",
  friendlyModel: friendlyCodex,
});

export const loadCodexDashboard = codexDashboard.load;
export const initCodexDashboard = codexDashboard.init;
