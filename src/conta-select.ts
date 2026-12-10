// Seletor de conta dos dashboards (combo no cabeçalho). Aparece com 2 ou mais
// contas do provedor e oferece "Todas as contas" + cada conta. As contas e a
// conta usada vêm na própria resposta do dashboard, então funciona igual no app
// e no navegador (servidor HTTP), onde os comandos de conta não estão liberados.
import { escapeHtml } from "./usage-format";

export interface ContaOpcao {
  chave: string;
  apelido: string | null;
  email: string | null;
}

/// Chave da opção "Todas as contas" (o backend trata vazio como sem filtro).
export const TODAS = "";

const CHECK_SVG = '<svg class="conta-op-check" viewBox="0 0 12 12" width="12" height="12" aria-hidden="true">' +
  '<path d="M2.5 6.3 5 8.7 9.5 3.5" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"/></svg>';

export const rotuloConta = (c: ContaOpcao): string => c.apelido ?? c.email ?? "Conta sem e-mail";

export interface SeletorConta {
  /// Redesenha com as contas da resposta e a conta usada (`null` = todas).
  render: (contas: ContaOpcao[], atual: string | null) => void;
}

/// Liga o combo cujos IDs começam com `prefixo` (`<prefixo>conta`, `-btn`,
/// `-rotulo`, `-menu`). `aoEscolher` recebe a chave escolhida (`TODAS` = todas).
export function criaSeletorConta(prefixo: string, aoEscolher: (chave: string) => void): SeletorConta {
  const el = (id: string): HTMLElement => document.getElementById(prefixo + id) as HTMLElement;
  const wrap = el("conta");
  const btn = el("conta-btn");
  const menu = el("conta-menu");
  let aberto = false;
  let atual = TODAS;

  function setAberto(open: boolean): void {
    aberto = open;
    menu.classList.toggle("hide", !open);
    btn.setAttribute("aria-expanded", String(open));
  }

  function render(contas: ContaOpcao[], conta: string | null): void {
    const visivel = contas.length >= 2;
    wrap.classList.toggle("hide", !visivel);
    if (!visivel) { setAberto(false); return; }
    atual = conta ?? TODAS;
    const opcoes: { chave: string; nome: string; email: string | null }[] = [
      { chave: TODAS, nome: "Todas as contas", email: null },
      ...contas.map((c) => ({ chave: c.chave, nome: rotuloConta(c), email: c.apelido ? c.email : null })),
    ];
    const escolhida = opcoes.find((o) => o.chave === atual) ?? opcoes[0];
    el("conta-rotulo").textContent = escolhida.nome;
    menu.innerHTML = opcoes.map((o) => {
      const email = o.email ? '<span class="conta-op-email">' + escapeHtml(o.email) + "</span>" : "";
      return '<button type="button" class="conta-op" role="option" data-chave="' + escapeHtml(o.chave) +
        '" aria-selected="' + (o === escolhida) + '"><span class="conta-op-textos"><span class="conta-op-nome">' +
        escapeHtml(o.nome) + "</span>" + email + "</span>" + CHECK_SVG + "</button>";
    }).join("");
  }

  btn.onclick = () => setAberto(!aberto);
  menu.onclick = (e) => {
    const op = (e.target as HTMLElement).closest<HTMLElement>(".conta-op");
    if (!op) return;
    const chave = op.dataset.chave ?? TODAS;
    setAberto(false);
    btn.focus();
    if (chave === atual) return;
    atual = chave;
    aoEscolher(chave);
  };
  // Setas andam entre as opções do menu aberto; Tab e Enter já valem por serem botões.
  menu.onkeydown = (e) => {
    if (e.key !== "ArrowDown" && e.key !== "ArrowUp") return;
    e.preventDefault();
    const ops = [...menu.querySelectorAll<HTMLElement>(".conta-op")];
    const i = ops.indexOf(document.activeElement as HTMLElement);
    const passo = e.key === "ArrowDown" ? 1 : -1;
    ops[(i + passo + ops.length) % ops.length]?.focus();
  };
  document.addEventListener("mousedown", (e) => {
    if (aberto && !wrap.contains(e.target as Node)) setAberto(false);
  });
  document.addEventListener("keydown", (e) => {
    if (e.key === "Escape" && aberto) { setAberto(false); btn.focus(); }
  });

  return { render };
}
