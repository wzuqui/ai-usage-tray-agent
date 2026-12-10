// Diálogo de confirmação genérico (o `#modal-overlay` do index.html): título,
// texto e o rótulo do botão de confirmar preenchidos a cada uso. Resolve `true` ao
// confirmar e `false` ao cancelar (botão, clique fora ou Esc).

export interface Confirmacao {
  titulo: string;
  /// HTML do corpo (texto fixo do app, nunca dado do usuário).
  corpoHtml: string;
  confirmar: string;
}

export function confirmar(opcoes: Confirmacao): Promise<boolean> {
  const overlay = document.getElementById("modal-overlay") as HTMLElement;
  const btnOk = document.getElementById("modal-confirm") as HTMLButtonElement;
  const btnCancel = document.getElementById("modal-cancel") as HTMLButtonElement;
  (document.getElementById("modal-title") as HTMLElement).textContent = opcoes.titulo;
  (document.getElementById("modal-body") as HTMLElement).innerHTML = opcoes.corpoHtml;
  btnOk.textContent = opcoes.confirmar;
  overlay.classList.remove("hide");
  btnCancel.focus();
  return new Promise((resolve) => {
    const fim = (ok: boolean): void => {
      overlay.classList.add("hide");
      btnOk.removeEventListener("click", onOk);
      btnCancel.removeEventListener("click", onCancel);
      overlay.removeEventListener("mousedown", onFora);
      document.removeEventListener("keydown", onTecla);
      resolve(ok);
    };
    const onOk = (): void => fim(true);
    const onCancel = (): void => fim(false);
    const onFora = (e: MouseEvent): void => { if (e.target === overlay) fim(false); };
    const onTecla = (e: KeyboardEvent): void => { if (e.key === "Escape") fim(false); };
    btnOk.addEventListener("click", onOk);
    btnCancel.addEventListener("click", onCancel);
    overlay.addEventListener("mousedown", onFora);
    document.addEventListener("keydown", onTecla);
  });
}
