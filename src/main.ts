// Shell do app: troca entre as seções (Uso atual / Dashboard Claude /
// Configurações) pelo menu lateral. Janela única, aberta pelo clique esquerdo
// no tray ou pelo item "Abrir". A seção padrão é "Uso atual".
import { silenciaEntrada } from "./anima";
import { initCodexDashboard, loadCodexDashboard } from "./codex-dashboard";
import { initDashboard, loadDashboard } from "./dashboard";
import { initEnvio, loadEnvio } from "./envio";
import { initGeminiDashboard, loadGeminiDashboard } from "./gemini-dashboard";
import { isTauri } from "./ipc";
import { initResets, loadResets } from "./resets";
import { initSettings } from "./settings";
import { initSobre } from "./sobre";
import { initTabSliders } from "./tabs";
import { checkUpdateStatus } from "./update-status";
import { initUsage, loadUsage } from "./usage";

// Modo navegador (servidor HTTP dos dashboards): expõe apenas as telas de leitura.
// As demais (Envio, Configurações, Sobre) dependem de comandos não publicados pelo
// servidor e ficam ocultas; o backend também recusa esses comandos via HTTP.
const VIEWS_SOMENTE_TAURI = ["envio", "settings", "sobre"];
if (!isTauri) {
  document.body.classList.add("modo-web");
  for (const view of VIEWS_SOMENTE_TAURI) {
    document.querySelector(`.nav-item[data-view="${view}"]`)?.remove();
  }
}

function activate(view: string): void {
  document.querySelectorAll(".nav-item").forEach((b) =>
    b.classList.toggle("on", (b as HTMLElement).dataset.view === view));
  document.querySelectorAll(".view").forEach((s) =>
    s.classList.toggle("on", s.id === "view-" + view));
  // A tela que entra sai de `display: none`, e com isso tudo lá dentro conta como
  // renderizado pela primeira vez: sem esta guarda, os blocos já abertos das
  // Configurações voltavam a crescer do zero a cada visita. A tela em si continua
  // com o seu fade (.view.on no CSS) — só as animações internas são caladas.
  const alvo = document.getElementById("view-" + view);
  if (alvo) silenciaEntrada(alvo);
  if (view === "envio") initEnvio();
  else if (view === "usage") void loadUsage();
  else if (view === "resets") initResets();
  else if (view === "dashboard") initDashboard();
  else if (view === "codex-dashboard") initCodexDashboard();
  else if (view === "gemini-dashboard") initGeminiDashboard();
  else if (view === "settings") initSettings();
  else if (view === "sobre") initSobre();
}

document.querySelectorAll(".nav-item").forEach((b) =>
  b.addEventListener("click", () => activate((b as HTMLElement).dataset.view ?? "usage")));

// Navegação programática entre telas (ex.: clique no chip de reset em "Uso atual").
window.addEventListener("aiusage:navigate", (e) => {
  const view = (e as CustomEvent<string>).detail;
  if (view) activate(view);
});

// Ao reabrir a janela (clique no tray / item "Abrir"), recarrega a seção ativa
// para não mostrar dados velhos. Ambas as cargas são baratas (snapshot/cache no
// backend).
window.addEventListener("focus", () => {
  if (document.getElementById("view-envio")?.classList.contains("on")) void loadEnvio();
  else if (document.getElementById("view-usage")?.classList.contains("on")) void loadUsage();
  else if (document.getElementById("view-resets")?.classList.contains("on")) void loadResets();
  else if (document.getElementById("view-dashboard")?.classList.contains("on")) void loadDashboard();
  else if (document.getElementById("view-codex-dashboard")?.classList.contains("on")) void loadCodexDashboard();
  else if (document.getElementById("view-gemini-dashboard")?.classList.contains("on")) void loadGeminiDashboard();
});

initTabSliders();
initUsage();

// Ao abrir a janela, verifica atualização (uma vez) — se houver, o item "Sobre"
// do menu ganha o badge "Atualização disponível". A tela "Sobre" reaproveita
// esse resultado (não re-verifica ao abrir). Só no Tauri: no navegador não há
// item "Sobre" nem o comando de update exposto.
if (isTauri) void checkUpdateStatus();