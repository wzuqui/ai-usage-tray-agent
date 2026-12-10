// Dashboard de uso local do Gemini (Antigravity CLI / agy), renderizado a
// partir dos transcripts em `~/.gemini/antigravity-cli/brain/` via comando IPC
// `get_gemini_stats`. Reaproveita a mesma estrutura visual do Dashboard Claude.
import { createLocalDashboard } from "./dashboard";

function friendlyGemini(model: string): string {
  const clean = model.replace(/^models\//, "");
  const parts = clean.split("-").filter(Boolean);
  if (parts.length === 0) return model;
  return parts
    .map((p) => (/^\d/.test(p) ? p : p[0].toUpperCase() + p.slice(1)))
    .join(" ");
}

const geminiDashboard = createLocalDashboard({
  prefix: "gemini-",
  prov: "gemini",
  secId: "dash-gemini",
  cmd: "get_gemini_stats",
  contas: false,
  emptyNote: "Sem dados no período (esta visão usa os transcripts locais do agy).",
  friendlyModel: friendlyGemini,
});

export const loadGeminiDashboard = geminiDashboard.load;
export const initGeminiDashboard = geminiDashboard.init;
