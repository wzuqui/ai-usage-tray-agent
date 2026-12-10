//! Widgets nativos que desenham o uso de IA dentro da barra de tarefas do
//! Windows, um elemento por provedor (Codex, Claude, Gemini), com suporte a
//! multiplos monitores (`Shell_TrayWnd` + `Shell_SecondaryTrayWnd`).
//!
//! Para cada barra selecionada e cada provedor habilitado cria uma pequena
//! janela e a torna filha da barra via Win32 `SetParent`, desenhando duas
//! linhas com GDI:
//!
//! ```text
//!         Claude
//! 20% (2:36h) | 50% (2d)
//! ```
//!
//! Cuidados: DPI por monitor, reposicionamento periodico, recriacao se o
//! Explorer reiniciar ou monitores mudarem, cor de texto pela cor real da barra
//! e fundo transparente por color-key.

#![cfg(target_os = "windows")]

use core::ffi::c_void;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread;

use serde::Serialize;
use windows::core::{w, BOOL, PCWSTR};
use windows::Win32::Foundation::{
    COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM,
};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::*;

const CLASS_NAME: PCWSTR = w!("AiUsageTaskbarWidget");
const TIMER_ID: usize = 1;
const WM_APP_UPDATE: u32 = WM_APP + 1;
const WM_APP_LAYOUT: u32 = WM_APP + 2;

/// Tamanho padrao da fonte em pontos (Segoe UI, regular).
const FONT_POINT_DEFAULT: i32 = 9;

/// Um item exibido na barra de tarefas (um provedor ou uma conta especifica).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskbarItem {
    /// Chave unica do item (ex.: `"claude:ab12cd"`, `"codex:ef3456"`, `"gemini"`).
    pub key: String,
    /// Linha superior desenhada na barra (ex.: `"Claude"`, `"Claude · Pessoal"`).
    pub label: String,
    /// Linha inferior (ex.: `"20% (2:36h) | 50% (2d)"`).
    pub detail: String,
}

/// Informacao de um monitor que possui barra de tarefas visivel no Windows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskbarMonitorInfo {
    /// Identificador do dispositivo de exibicao no Windows (ex.: `\\.\DISPLAY1`).
    pub id: String,
    /// Numero sequencial (1, 2, 3...) em ordem estavel (principal primeiro).
    pub numero: usize,
    pub principal: bool,
    pub largura: i32,
    pub altura: i32,
}

/// Em quais barras de tarefas do Windows exibir os indicadores.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MonitorFilter {
    /// Apenas na barra do monitor principal (`Shell_TrayWnd`, comportamento padrao).
    Principal,
    /// Em todos os monitores com barra de tarefas visivel.
    Todos,
    /// Apenas nos monitores cujos ids (`\\.\DISPLAY1`, ...) estao nesta lista.
    Selecionados(Vec<String>),
}

impl MonitorFilter {
    fn matches(&self, device_id: &str, is_primary: bool) -> bool {
        match self {
            MonitorFilter::Principal => is_primary,
            MonitorFilter::Todos => true,
            MonitorFilter::Selecionados(ids) => {
                ids.iter().any(|id| id.eq_ignore_ascii_case(device_id))
            }
        }
    }
}

struct SlotState {
    /// ID estavel deste slot (guardado em `GWLP_USERDATA` da janela Win32).
    id: usize,
    key: String,
    label: String,
    detail: String,
    enabled: bool,
    /// HWNDs das janelas ativas deste slot (uma por barra de tarefas ativa).
    /// Guardados como isize porque HWND nao e' `Send`.
    hwnds: Vec<isize>,
}

/// Estado local (thread dos widgets) de uma barra de tarefas ativa.
struct BarState {
    is_primary: bool,
    /// Mapa `slot_id -> widget_hwnd` para os widgets filhos desta barra.
    widgets: BTreeMap<usize, isize>,
    /// Ultima borda conhecida de um widget vizinho (-1 = nenhuma).
    sticky_strip: i32,
    /// Quantos ticks seguidos o vizinho nao foi detectado.
    strip_missing: i32,
    /// Ultimo lado configurado observado (-1 = nenhum).
    last_side: i32,
}

impl BarState {
    fn new(is_primary: bool) -> Self {
        Self {
            is_primary,
            widgets: BTreeMap::new(),
            sticky_strip: -1,
            strip_missing: 0,
            last_side: -1,
        }
    }
}

static STATE: OnceLock<Mutex<Vec<SlotState>>> = OnceLock::new();
static NEXT_SLOT_ID: AtomicUsize = AtomicUsize::new(1);
static MONITORS: OnceLock<Mutex<MonitorFilter>> = OnceLock::new();
static STARTED: AtomicBool = AtomicBool::new(false);
static CLASS_REGISTERED: AtomicBool = AtomicBool::new(false);
/// Deslocamento horizontal (px): negativo move para a esquerda, positivo para a direita.
static OFFSET: AtomicI32 = AtomicI32::new(0);
/// Lado da barra onde os widgets sao ancorados: `false` = direita (padrao),
/// `true` = esquerda (util com o menu Iniciar centralizado, deixando a ponta
/// esquerda livre). O calculo de "adivinhar" a posicao e' espelhado.
static SIDE_LEFT: AtomicBool = AtomicBool::new(false);
/// Tamanho da fonte em pontos (configuravel via `barraTarefas.tamanhoFonte`).
static FONT_POINT: AtomicI32 = AtomicI32::new(FONT_POINT_DEFAULT);
/// Cor da fonte como COLORREF (0x00BBGGRR) ou -1 = automatico (preto/branco
/// conforme a cor real da barra). Configuravel via `barraTarefas.corFonte`.
static FONT_COLOR: AtomicI32 = AtomicI32::new(-1);
/// Aliases dos callbacks boxados (evitam repetir o `dyn Fn` e satisfazem o
/// clippy::type_complexity).
type ActivateCallback = Box<dyn Fn() + Send + Sync>;
type MenuCommandCallback = Box<dyn Fn(&str) + Send + Sync>;
/// Callback acionado quando o usuario clica num widget (abrir a janela do app).
static ON_ACTIVATE: OnceLock<ActivateCallback> = OnceLock::new();
/// Callback acionado quando um item do menu de contexto (clique direito) e'
/// escolhido. Recebe o id do item (mesmos ids do menu do tray).
static ON_MENU_COMMAND: OnceLock<MenuCommandCallback> = OnceLock::new();
/// Estado de pausa atual, para rotular o item "Pausar/Retomar envio" no menu.
static PAUSED: AtomicBool = AtomicBool::new(false);

// Ids dos itens do menu de contexto (clique direito). Mapeiam para os mesmos
// ids de acao do menu do tray (ver `handle_menu_event` no lib.rs).
const CMD_OPEN_APP: usize = 1;
const CMD_OPEN_CONFIG: usize = 2;
const CMD_OPEN_LOGS: usize = 3;
const CMD_TOGGLE_PAUSE: usize = 5;
const CMD_QUIT: usize = 6;
const CMD_CHECK_UPDATES: usize = 7;

/// Converte o id numerico do menu Win32 no id de acao usado por `handle_menu_event`.
fn menu_command_id(cmd: usize) -> Option<&'static str> {
    match cmd {
        CMD_OPEN_APP => Some("open_app"),
        CMD_OPEN_CONFIG => Some("open_config"),
        CMD_OPEN_LOGS => Some("open_logs"),
        CMD_TOGGLE_PAUSE => Some("toggle_pause"),
        CMD_CHECK_UPDATES => Some("check_updates"),
        CMD_QUIT => Some("quit"),
        _ => None,
    }
}

fn state() -> &'static Mutex<Vec<SlotState>> {
    STATE.get_or_init(|| Mutex::new(Vec::new()))
}

fn monitors_lock() -> std::sync::MutexGuard<'static, MonitorFilter> {
    MONITORS
        .get_or_init(|| Mutex::new(MonitorFilter::Principal))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Define em quais monitores os indicadores da barra de tarefas aparecem.
/// Aplicado no proximo tick (~1s) da thread dos widgets.
pub fn set_monitors(filter: MonitorFilter) {
    *monitors_lock() = filter;
}

/// Lista os monitores que possuem barra de tarefas visivel no Windows, em ordem
/// estavel (monitor principal primeiro, depois da esquerda para a direita).
pub fn list_monitors() -> Vec<TaskbarMonitorInfo> {
    let bars = unsafe { discover_taskbars() };
    bars.into_iter()
        .enumerate()
        .map(|(i, bar)| TaskbarMonitorInfo {
            id: bar.device_id,
            numero: i + 1,
            principal: bar.is_primary,
            largura: bar.width,
            altura: bar.height,
        })
        .collect()
}

/// Trava o estado recuperando de um eventual envenenamento do Mutex (panic
/// anterior com o lock seguro). Critico nos callbacks `extern "system"` (wnd_proc/
/// paint): um `unwrap()` que desse panic ali estaria fazendo unwind atraves da
/// fronteira FFI (comportamento indefinido). Recuperar o guard evita o panic.
fn lock_state() -> std::sync::MutexGuard<'static, Vec<SlotState>> {
    state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

thread_local! {
    /// Fontes cacheadas por altura em pixels (suporta monitores com DPIs diferentes
    /// sem destruir/recriar HFONT a cada paint).
    static FONT_CACHE: RefCell<BTreeMap<i32, HFONT>> = const { RefCell::new(BTreeMap::new()) };
    /// Cor de fundo/color-key amostrada da barra, por HWND do widget.
    static KEY_COLORS: RefCell<BTreeMap<isize, u32>> = const { RefCell::new(BTreeMap::new()) };
    /// Barras de tarefas atualmente gerenciadas, indexadas pelo HWND da barra.
    static BARS: RefCell<BTreeMap<isize, BarState>> = const { RefCell::new(BTreeMap::new()) };
}

/// Ticks (~segundos) que mantemos a ultima posicao do vizinho quando ele some
/// da deteccao — cobre o painel de configuracoes rapidas aberto, que faz alguns
/// widgets (ex.: monitores de rede) sumirem temporariamente.
const STRIP_GRACE_TICKS: i32 = 120;

const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF((r as u32) | ((g as u32) << 8) | ((b as u32) << 16))
}

/// Inicia a thread dos widgets. Idempotente.
pub fn start() {
    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    thread::spawn(run_thread);
}

/// Define o deslocamento horizontal (px) dos widgets na barra. Negativo move
/// para a esquerda, positivo para a direita (util para nao sobrepor toolbars).
pub fn set_offset(px: i32) {
    OFFSET.store(px, Ordering::Relaxed);
}

/// Define o lado da barra onde os widgets ficam: `true` = esquerda, `false` =
/// direita (padrao). A deteccao da posicao e' espelhada conforme o lado.
pub fn set_side(left: bool) {
    SIDE_LEFT.store(left, Ordering::Relaxed);
}

/// Define o tamanho da fonte em pontos. A fonte e o layout sao recalculados no
/// proximo ciclo (a cache de fonte e' por altura em pixels).
pub fn set_font_size(pt: i32) {
    FONT_POINT.store(pt.max(1), Ordering::Relaxed);
}

/// Define a cor da fonte. `Some((r, g, b))` fixa a cor; `None` volta ao modo
/// automatico (preto/branco conforme a cor real da barra).
pub fn set_font_color(rgb: Option<(u8, u8, u8)>) {
    let value = match rgb {
        Some((r, g, b)) => (r as i32) | ((g as i32) << 8) | ((b as i32) << 16),
        None => -1,
    };
    FONT_COLOR.store(value, Ordering::Relaxed);
}

/// Registra o callback chamado quando o usuario clica num widget (ex.: mostrar a
/// janela do app). So o primeiro registro vale.
pub fn set_on_activate<F: Fn() + Send + Sync + 'static>(callback: F) {
    let _ = ON_ACTIVATE.set(Box::new(callback));
}

/// Registra o callback chamado quando um item do menu de contexto (clique
/// direito no widget) e' escolhido. So o primeiro registro vale.
pub fn set_on_menu_command<F: Fn(&str) + Send + Sync + 'static>(callback: F) {
    let _ = ON_MENU_COMMAND.set(Box::new(callback));
}

/// Informa o estado de pausa atual (para o rotulo do item de menu).
pub fn set_paused(paused: bool) {
    PAUSED.store(paused, Ordering::Relaxed);
}

/// Cor da fonte configurada, ou `None` se estiver em modo automatico.
fn font_color_override() -> Option<COLORREF> {
    let value = FONT_COLOR.load(Ordering::Relaxed);
    if value < 0 {
        None
    } else {
        Some(COLORREF(value as u32))
    }
}

/// Atualiza a lista completa de itens exibidos na barra de tarefas (na ordem
/// esquerda → direita) e pede repintura/relayout em todas as barras ativas
/// apenas quando algo mudou.
///
/// A criacao/destruicao das janelas acontece na thread dos widgets (proximo
/// tick do timer); mudancas de texto ou ordem em janelas ja' existentes sao
/// repintadas e redimensionadas imediatamente.
pub fn set_items(items: Vec<TaskbarItem>) {
    let order: Vec<String> = items.iter().map(|item| item.key.clone()).collect();
    let order_changed = {
        let mut current = order_lock();
        if *current != order {
            *current = order;
            true
        } else {
            false
        }
    };

    let (changed_hwnds, layout_hwnd) = {
        let mut slots = lock_state();
        let mut prev_enabled: Vec<(usize, bool)> = Vec::with_capacity(slots.len());
        for slot in slots.iter_mut() {
            prev_enabled.push((slot.id, slot.enabled));
            slot.enabled = false;
        }
        let mut to_notify = Vec::new();
        let mut any_text_changed = false;
        let mut any_existing_hwnd: isize = 0;

        for item in items {
            if let Some(slot) = slots.iter_mut().find(|s| s.key == item.key) {
                let text_changed = slot.label != item.label || slot.detail != item.detail;
                if text_changed {
                    slot.label = item.label;
                    slot.detail = item.detail;
                    any_text_changed = true;
                }
                slot.enabled = true;
                for &hwnd in &slot.hwnds {
                    if hwnd != 0 {
                        if any_existing_hwnd == 0 {
                            any_existing_hwnd = hwnd;
                        }
                        if text_changed {
                            to_notify.push(hwnd);
                        }
                    }
                }
            } else {
                let id = NEXT_SLOT_ID.fetch_add(1, Ordering::Relaxed);
                slots.push(SlotState {
                    id,
                    key: item.key,
                    label: item.label,
                    detail: item.detail,
                    enabled: true,
                    hwnds: Vec::new(),
                });
            }
        }

        let enabled_changed = slots.iter().any(|s| {
            prev_enabled
                .iter()
                .find(|&&(id, _)| id == s.id)
                .map(|&(_, was)| was != s.enabled)
                .unwrap_or(true)
        });
        let needs_layout =
            (order_changed || any_text_changed || enabled_changed) && any_existing_hwnd != 0;
        (to_notify, if needs_layout { any_existing_hwnd } else { 0 })
    };

    if layout_hwnd != 0 {
        unsafe {
            let _ = PostMessageW(
                Some(HWND(layout_hwnd as *mut c_void)),
                WM_APP_LAYOUT,
                WPARAM(0),
                LPARAM(0),
            );
        }
    } else {
        for hwnd in changed_hwnds {
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(hwnd as *mut c_void)),
                    WM_APP_UPDATE,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }
}

/// Ordem de exibicao dos itens (chaves), aplicada ao POSICIONAMENTO.
static ORDER: OnceLock<Mutex<Vec<String>>> = OnceLock::new();

fn order_lock() -> std::sync::MutexGuard<'static, Vec<String>> {
    ORDER
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn run_thread() {
    unsafe {
        register_class();
        maintain();
        SetTimer(None, TIMER_ID, 1000, None);

        let mut msg = MSG::default();
        loop {
            let result = GetMessageW(&mut msg, None, 0, 0);
            // 0 = WM_QUIT, -1 = erro.
            if result.0 == 0 || result.0 == -1 {
                break;
            }
            // Timer de thread (msg.hwnd nulo): roda manutencao fora do WndProc.
            // Obs.: com hWnd=NULL o SetTimer gera um ID proprio, entao nao da
            // para filtrar por TIMER_ID; basta ser um WM_TIMER da thread.
            if msg.hwnd.0.is_null() && msg.message == WM_TIMER {
                maintain();
                continue;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

unsafe fn module_handle() -> HINSTANCE {
    match GetModuleHandleW(PCWSTR::null()) {
        Ok(module) => HINSTANCE(module.0),
        Err(_) => HINSTANCE(core::ptr::null_mut()),
    }
}

unsafe fn register_class() {
    if CLASS_REGISTERED.swap(true, Ordering::SeqCst) {
        return;
    }
    let class = WNDCLASSW {
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(wnd_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: module_handle(),
        hIcon: HICON::default(),
        hCursor: HCURSOR::default(),
        hbrBackground: HBRUSH::default(),
        lpszMenuName: PCWSTR::null(),
        lpszClassName: CLASS_NAME,
    };
    RegisterClassW(&class);
}

struct DiscoveredTaskbar {
    hwnd: isize,
    device_id: String,
    is_primary: bool,
    left: i32,
    top: i32,
    width: i32,
    height: i32,
}

fn is_class_name(name: &[u16], expected: &str) -> bool {
    name.iter().copied().eq(expected.encode_utf16())
}

unsafe extern "system" fn taskbar_enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let list = &mut *(lparam.0 as *mut Vec<DiscoveredTaskbar>);
    if !IsWindowVisible(hwnd).as_bool() {
        return BOOL(1);
    }
    let mut class_buf = [0u16; 64];
    let len = GetClassNameW(hwnd, &mut class_buf);
    if len <= 0 {
        return BOOL(1);
    }
    let slice = &class_buf[..len as usize];
    let is_primary_class = is_class_name(slice, "Shell_TrayWnd");
    let is_secondary_class = !is_primary_class && is_class_name(slice, "Shell_SecondaryTrayWnd");
    if !is_primary_class && !is_secondary_class {
        return BOOL(1);
    }

    let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = core::mem::size_of::<MONITORINFOEXW>() as u32;
    let ok = GetMonitorInfoW(monitor, &mut info.monitorInfo as *mut MONITORINFO).as_bool();

    let (device_id, is_primary, left, top, width, height) = if ok {
        let nul = info
            .szDevice
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(info.szDevice.len());
        let dev = String::from_utf16_lossy(&info.szDevice[..nul]);
        let r = info.monitorInfo.rcMonitor;
        let primary = is_primary_class || (info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0;
        (
            dev,
            primary,
            r.left,
            r.top,
            r.right - r.left,
            r.bottom - r.top,
        )
    } else {
        let fallback_id = if is_primary_class {
            "primary".to_string()
        } else {
            format!("secondary-{}", hwnd.0 as isize)
        };
        (fallback_id, is_primary_class, 0, 0, 0, 0)
    };

    list.push(DiscoveredTaskbar {
        hwnd: hwnd.0 as isize,
        device_id,
        is_primary,
        left,
        top,
        width,
        height,
    });
    BOOL(1)
}

/// Enumera todas as barras de tarefas visiveis no Windows (principal e
/// secundarias), ordenadas de forma estavel: principal primeiro, depois da
/// esquerda para a direita (e de cima para baixo).
unsafe fn discover_taskbars() -> Vec<DiscoveredTaskbar> {
    let mut bars: Vec<DiscoveredTaskbar> = Vec::new();
    let _ = EnumWindows(
        Some(taskbar_enum_proc),
        LPARAM(&mut bars as *mut Vec<DiscoveredTaskbar> as isize),
    );
    bars.sort_by(|a, b| {
        b.is_primary
            .cmp(&a.is_primary)
            .then_with(|| a.left.cmp(&b.left))
            .then_with(|| a.top.cmp(&b.top))
            .then_with(|| a.device_id.cmp(&b.device_id))
    });
    bars
}

/// Garante que cada barra de tarefas selecionada tenha os widgets habilitados
/// criados, anexados e posicionados; destroi widgets de barras desmarcadas,
/// desconectadas ou de provedores desabilitados.
unsafe fn maintain() {
    let filter = monitors_lock().clone();
    let active_bars: Vec<DiscoveredTaskbar> = discover_taskbars()
        .into_iter()
        .filter(|bar| filter.matches(&bar.device_id, bar.is_primary))
        .collect();

    // Remove barras que sumiram (Explorer reiniciou, monitor desconectado ou
    // usuario desmarcou o monitor nas Configuracoes) e destroi seus widgets.
    let mut removed_widgets: Vec<isize> = Vec::new();
    BARS.with(|bars| {
        let mut map = bars.borrow_mut();
        let stale: Vec<isize> = map
            .keys()
            .copied()
            .filter(|hwnd| !active_bars.iter().any(|b| b.hwnd == *hwnd))
            .collect();
        for bar_hwnd in stale {
            if let Some(bar) = map.remove(&bar_hwnd) {
                for &w in bar.widgets.values() {
                    if w != 0 {
                        removed_widgets.push(w);
                    }
                }
            }
        }
        for bar in &active_bars {
            map.entry(bar.hwnd)
                .or_insert_with(|| BarState::new(bar.is_primary));
        }
    });
    for w in removed_widgets {
        KEY_COLORS.with(|cache| {
            cache.borrow_mut().remove(&w);
        });
        let handle = HWND(w as *mut c_void);
        if IsWindow(Some(handle)).as_bool() {
            let _ = DestroyWindow(handle);
        }
    }

    // Snapshot dos slots (sem segurar lock durante Win32).
    let slot_snapshot: Vec<(usize, bool)> = {
        let slots = lock_state();
        slots.iter().map(|slot| (slot.id, slot.enabled)).collect()
    };

    // Para cada barra ativa, cria/destroi widgets conforme `slot_snapshot`.
    for bar_info in &active_bars {
        let taskbar = HWND(bar_info.hwnd as *mut c_void);
        let current_widgets = BARS.with(|bars| {
            bars.borrow()
                .get(&bar_info.hwnd)
                .map(|b| b.widgets.clone())
                .unwrap_or_default()
        });

        let mut updated_widgets: BTreeMap<usize, isize> = BTreeMap::new();
        for &(id, enabled) in &slot_snapshot {
            let w = current_widgets.get(&id).copied().unwrap_or(0);
            let exists = w != 0 && IsWindow(Some(HWND(w as *mut c_void))).as_bool();
            if enabled {
                if exists {
                    updated_widgets.insert(id, w);
                } else if let Some(handle) = create_widget(taskbar, id) {
                    updated_widgets.insert(id, handle.0 as isize);
                }
            } else if w != 0 {
                if exists {
                    let _ = DestroyWindow(HWND(w as *mut c_void));
                }
                KEY_COLORS.with(|cache| {
                    cache.borrow_mut().remove(&w);
                });
            }
        }
        // Destroi eventuais widgets de slots que ja' sairam do STATE.
        for (&id, &w) in &current_widgets {
            if !slot_snapshot.iter().any(|&(sid, _)| sid == id) && w != 0 {
                let handle = HWND(w as *mut c_void);
                if IsWindow(Some(handle)).as_bool() {
                    let _ = DestroyWindow(handle);
                }
                KEY_COLORS.with(|cache| {
                    cache.borrow_mut().remove(&w);
                });
            }
        }

        BARS.with(|bars| {
            if let Some(bar) = bars.borrow_mut().get_mut(&bar_info.hwnd) {
                bar.widgets = updated_widgets;
                bar.is_primary = bar_info.is_primary;
            }
        });
    }

    // Sincroniza a lista de HWNDs ativos no STATE para que `set_items`
    // consiga notificar todas as barras e remove slots desabilitados.
    let hwnds_by_slot: BTreeMap<usize, Vec<isize>> = BARS.with(|bars| {
        let map = bars.borrow();
        let mut acc: BTreeMap<usize, Vec<isize>> = BTreeMap::new();
        for bar in map.values() {
            for (&id, &w) in &bar.widgets {
                if w != 0 {
                    acc.entry(id).or_default().push(w);
                }
            }
        }
        acc
    });
    let disabled_ids: Vec<usize> = slot_snapshot
        .iter()
        .filter(|&&(_, enabled)| !enabled)
        .map(|&(id, _)| id)
        .collect();
    {
        let mut slots = lock_state();
        for slot in slots.iter_mut() {
            slot.hwnds = hwnds_by_slot.get(&slot.id).cloned().unwrap_or_default();
        }
        if !disabled_ids.is_empty() {
            slots.retain(|s| s.enabled || !disabled_ids.contains(&s.id));
        }
    }

    // Posiciona os widgets em cada barra ativa.
    for bar_info in &active_bars {
        position_widgets(HWND(bar_info.hwnd as *mut c_void));
    }
}

unsafe fn create_widget(taskbar: HWND, index: usize) -> Option<HWND> {
    // Janelas com parent em outro processo nao podem ser criadas direto como
    // WS_CHILD (CreateWindowEx retorna ERROR_ALREADY_EXISTS). Cria-se como
    // top-level WS_POPUP oculta e depois reparenta-se com SetParent.
    //
    // Sem WS_EX_TRANSPARENT: o widget recebe cliques (WM_LBUTTONUP) para abrir o
    // app. WS_EX_NOACTIVATE mantem o foco onde estava (nao "rouba" ativacao); os
    // pixels do color-key continuam deixando o clique passar, entao o alvo
    // clicavel e' efetivamente o texto.
    let result = CreateWindowExW(
        WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
        CLASS_NAME,
        PCWSTR::null(),
        WS_POPUP,
        0,
        0,
        10,
        10,
        None,
        None,
        Some(module_handle()),
        None,
    );
    let hwnd = result.ok()?;

    if SetParent(hwnd, Some(taskbar)).is_err() {
        let _ = DestroyWindow(hwnd);
        return None;
    }

    // Identifica qual provedor esta janela representa.
    SetWindowLongPtrW(hwnd, GWLP_USERDATA, index as isize);
    // Converte para janela filha visivel e aplica a mudanca de estilo.
    SetWindowLongPtrW(hwnd, GWL_STYLE, (WS_CHILD | WS_VISIBLE).0 as isize);
    let _ = SetWindowPos(
        hwnd,
        Some(HWND_TOP),
        0,
        0,
        10,
        10,
        SWP_FRAMECHANGED | SWP_NOACTIVATE | SWP_SHOWWINDOW,
    );
    let _ = ShowWindow(hwnd, SW_SHOWNA);
    Some(hwnd)
}

/// Aplica a logica de "carencia" (sticky) ao limite detectado do vizinho, por
/// barra de tarefas: se ele sumiu temporariamente da deteccao (ex.: painel de
/// config. rapidas aberto), mantem a ultima posicao por `STRIP_GRACE_TICKS`
/// ticks. Reseta o estado quando o lado configurado muda.
fn sticky_boundary(bar_hwnd: isize, detected: Option<i32>, side_left: bool) -> Option<i32> {
    BARS.with(|bars| {
        let mut map = bars.borrow_mut();
        let Some(bar) = map.get_mut(&bar_hwnd) else {
            return detected;
        };
        let side = side_left as i32;
        if bar.last_side != side {
            bar.last_side = side;
            bar.sticky_strip = -1;
            bar.strip_missing = 0;
        }
        match detected {
            Some(value) => {
                bar.sticky_strip = value;
                bar.strip_missing = 0;
                Some(value)
            }
            None => {
                bar.strip_missing += 1;
                if bar.sticky_strip >= 0 && bar.strip_missing < STRIP_GRACE_TICKS {
                    Some(bar.sticky_strip)
                } else {
                    bar.sticky_strip = -1;
                    None
                }
            }
        }
    })
}

/// Encontra a borda esquerda da area de bandeja/relogio a direita da barra.
/// Na barra principal e' `TrayNotifyWnd`; em barras secundarias tenta
/// `ClockButton` / `TrayClockWClass` antes de cair na borda direita da barra.
unsafe fn right_anchor_in_client(taskbar: HWND, is_primary: bool) -> Option<i32> {
    if is_primary {
        if let Ok(tray) = FindWindowExW(Some(taskbar), None, w!("TrayNotifyWnd"), PCWSTR::null()) {
            if let Some(x) = window_left_in_client(taskbar, tray) {
                return Some(x);
            }
        }
    }
    for class in [w!("ClockButton"), w!("TrayClockWClass")] {
        if let Ok(clock) = FindWindowExW(Some(taskbar), None, class, PCWSTR::null()) {
            if let Some(x) = window_left_in_client(taskbar, clock) {
                return Some(x);
            }
        }
    }
    None
}

/// Posiciona os widgets habilitados em `taskbar`, empilhados horizontalmente.
/// Por padrao ancora a direita (a esquerda da bandeja/relogio ou de outros
/// widgets embutidos na faixa direita). Com `lado = "esquerda"` ancora a
/// esquerda (a direita de eventuais widgets na ponta esquerda). O
/// `deslocamento` (negativo = esquerda, positivo = direita) vale nos dois.
unsafe fn position_widgets(taskbar: HWND) {
    let bar_hwnd = taskbar.0 as isize;
    let Some((bar_widgets, is_primary)) = BARS.with(|bars| {
        bars.borrow()
            .get(&bar_hwnd)
            .map(|b| (b.widgets.clone(), b.is_primary))
    }) else {
        return;
    };

    let dpi = {
        let value = GetDpiForWindow(taskbar);
        if value == 0 {
            96
        } else {
            value
        }
    };
    let scale = dpi as f32 / 96.0;

    let mut taskbar_rect = RECT::default();
    if GetClientRect(taskbar, &mut taskbar_rect).is_err() {
        return;
    }
    let height = taskbar_rect.bottom - taskbar_rect.top;
    if height <= 0 {
        return;
    }

    // Monta a lista de widgets habilitados desta barra e a ORDENA pela ordem
    // configurada (por chave). O `id` continua sendo o identificador estavel no STATE.
    let order = order_lock().clone();
    let layout: Vec<(usize, isize, String, String)> = {
        let slots = lock_state();
        let mut rows: Vec<(usize, isize, String, String, String)> = slots
            .iter()
            .filter_map(|slot| {
                let hwnd = *bar_widgets.get(&slot.id)?;
                if slot.enabled && hwnd != 0 {
                    Some((
                        slot.id,
                        hwnd,
                        slot.detail.clone(),
                        slot.label.clone(),
                        slot.key.clone(),
                    ))
                } else {
                    None
                }
            })
            .collect();
        rows.sort_by_key(|(_, _, _, _, key)| {
            order.iter().position(|k| k == key).unwrap_or(usize::MAX)
        });
        rows.into_iter()
            .map(|(id, hwnd, detail, label, _key)| (id, hwnd, detail, label))
            .collect()
    };
    if layout.is_empty() {
        return;
    }

    let font = get_font(dpi);
    let gap = (3.0 * scale) as i32; // gap ate o vizinho
    let between = (6.0 * scale) as i32; // gap entre widgets
    let offset = OFFSET.load(Ordering::Relaxed);
    let side_left = SIDE_LEFT.load(Ordering::Relaxed);

    // Calcula (x, largura) de cada widget conforme o lado.
    let mut placements: Vec<(usize, isize, i32, i32)> = Vec::with_capacity(layout.len());

    let widgets = strip_widgets(taskbar, scale);
    let gap_tol = (24.0 * scale) as i32;
    let bar_width = taskbar_rect.right - taskbar_rect.left;

    if side_left {
        let strip = sticky_boundary(
            bar_hwnd,
            cluster_edge_left(&widgets, taskbar_rect.left, gap_tol, bar_width),
            true,
        );
        let mut boundary = taskbar_rect.left;
        if let Some(right) = strip {
            if right > boundary {
                boundary = right;
            }
        }
        let mut x_left = boundary + gap + offset;
        for (index, hwnd, detail, label) in layout.iter() {
            let width = measure_text(label, font, scale).max(measure_text(detail, font, scale));
            let x = x_left.max(0);
            placements.push((*index, *hwnd, x, width));
            x_left = x + width + between;
        }
    } else {
        let base = right_anchor_in_client(taskbar, is_primary).unwrap_or(taskbar_rect.right);
        let strip = sticky_boundary(
            bar_hwnd,
            cluster_edge_right(&widgets, base, gap_tol, bar_width),
            false,
        );

        let mut boundary = base;
        if let Some(left) = strip {
            if left > 0 && left < boundary {
                boundary = left;
            }
        }
        let mut x_right = boundary - gap + offset;
        for (index, hwnd, detail, label) in layout.iter().rev() {
            let width = measure_text(label, font, scale).max(measure_text(detail, font, scale));
            let x = (x_right - width).max(0);
            placements.push((*index, *hwnd, x, width));
            x_right = x - between;
        }
    }

    // Aplica posicao + cor de fundo (color-key) amostrada da barra atras de cada
    // widget, para o ClearType misturar contra a cor verdadeira (sem halo cinza).
    for (_index, hwnd, x, width) in placements {
        let widget = HWND(hwnd as *mut c_void);
        let bar = sample_bar_color(widget).unwrap_or_else(|| compute_colors().1);
        KEY_COLORS.with(|cache| {
            cache.borrow_mut().insert(hwnd, bar.0);
        });
        let _ = SetLayeredWindowAttributes(widget, bar, 0, LWA_COLORKEY);
        let _ = SetWindowPos(widget, Some(HWND_TOP), x, 0, width, height, SWP_NOACTIVATE);
        let _ = InvalidateRect(Some(widget), None, true);
    }
}

/// Amostra a cor da barra de tarefas num ponto logo a esquerda do widget.
unsafe fn sample_bar_color(widget: HWND) -> Option<COLORREF> {
    let mut rect = RECT::default();
    if GetWindowRect(widget, &mut rect).is_err() {
        return None;
    }
    let x = rect.left - 8;
    let y = (rect.top + rect.bottom) / 2;
    let screen = GetDC(None);
    if screen.0.is_null() {
        return None;
    }
    let pixel = GetPixel(screen, x, y);
    ReleaseDC(None, screen);
    if pixel.0 == CLR_INVALID {
        None
    } else {
        Some(pixel)
    }
}

/// Borda esquerda de uma janela convertida para coordenadas de cliente da barra.
unsafe fn window_left_in_client(taskbar: HWND, window: HWND) -> Option<i32> {
    let mut rect = RECT::default();
    if GetWindowRect(window, &mut rect).is_err() {
        return None;
    }
    let mut point = POINT {
        x: rect.left,
        y: rect.top,
    };
    let _ = ScreenToClient(taskbar, &mut point);
    Some(point.x)
}

struct WidgetScan {
    taskbar: isize,
    width_limit: i32,
    /// Bordas (esquerda, direita) de cada janela estreita, em coordenadas de
    /// cliente da barra.
    rects: Vec<(i32, i32)>,
}

/// True se o nome da classe e' o de um dos nossos proprios widgets.
fn is_our_widget_class(name: &[u16]) -> bool {
    name.iter()
        .copied()
        .eq("AiUsageTaskbarWidget".encode_utf16())
}

unsafe extern "system" fn widget_scan_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let context = &mut *(lparam.0 as *mut WidgetScan);

    if !IsWindowVisible(hwnd).as_bool() {
        return BOOL(1);
    }
    // Ignora nossas proprias janelas (senao ancorariamos ao lado de nos mesmos).
    let mut class_buffer = [0u16; 64];
    let class_len = GetClassNameW(hwnd, &mut class_buffer);
    if class_len > 0 && is_our_widget_class(&class_buffer[..class_len as usize]) {
        return BOOL(1);
    }
    let mut rect = RECT::default();
    if GetWindowRect(hwnd, &mut rect).is_err() {
        return BOOL(1);
    }
    let width = rect.right - rect.left;
    // So janelas estreitas: exclui os containers largos do sistema (area de
    // tarefas, lista centralizada de apps, etc.).
    if width <= 0 || width > context.width_limit {
        return BOOL(1);
    }
    let taskbar = HWND(context.taskbar as *mut c_void);
    let mut point = POINT {
        x: rect.left,
        y: rect.top,
    };
    let _ = ScreenToClient(taskbar, &mut point);
    context.rects.push((point.x, point.x + width));
    BOOL(1)
}

/// Coleta as janelas-filhas estreitas da barra (widgets de terceiros), em
/// coordenadas de cliente, como pares (borda esquerda, borda direita).
unsafe fn strip_widgets(taskbar: HWND, scale: f32) -> Vec<(i32, i32)> {
    let mut context = WidgetScan {
        taskbar: taskbar.0 as isize,
        width_limit: (500.0 * scale) as i32,
        rects: Vec::new(),
    };
    let _ = EnumChildWindows(
        Some(taskbar),
        Some(widget_scan_proc),
        LPARAM(&mut context as *mut WidgetScan as isize),
    );
    context.rects
}

/// Borda esquerda do *cluster* de widgets colados a `base` pela direita,
/// caminhando para a esquerda por janelas contiguas (vao <= `gap_tol`). Comeca
/// na bandeja e absorve cada widget que encosta no limite atual, estendendo-o ate
/// a borda esquerda do widget. Janelas soltas no meio da barra (ex.: posicoes
/// transitorias no boot, longe da bandeja) nao sao contiguas e sao ignoradas.
/// Retorna `None` se nada foi absorvido. Trava de seguranca: nunca ancora antes
/// da metade da barra, evitando colar o widget ao Iniciar centralizado.
fn cluster_edge_right(
    widgets: &[(i32, i32)],
    base: i32,
    gap_tol: i32,
    bar_width: i32,
) -> Option<i32> {
    let floor = bar_width / 2;
    let mut boundary = base;
    loop {
        let mut next = boundary;
        for &(left, right) in widgets {
            // Widget que encosta no limite atual pela esquerda e o estende.
            if left < next && right >= boundary - gap_tol {
                next = next.min(left);
            }
        }
        if next < boundary && next >= floor {
            boundary = next;
        } else {
            break;
        }
    }
    if boundary < base {
        Some(boundary)
    } else {
        None
    }
}

/// Espelho de [`cluster_edge_right`] para o lado esquerdo: borda direita do
/// cluster colado a `base` (ponta esquerda da barra) caminhando para a direita.
/// Trava de seguranca: nunca passa da metade da barra.
fn cluster_edge_left(
    widgets: &[(i32, i32)],
    base: i32,
    gap_tol: i32,
    bar_width: i32,
) -> Option<i32> {
    let ceil = bar_width / 2;
    let mut boundary = base;
    loop {
        let mut next = boundary;
        for &(left, right) in widgets {
            // Widget que encosta no limite atual pela direita e o estende.
            if right > next && left <= boundary + gap_tol {
                next = next.max(right);
            }
        }
        if next > boundary && next <= ceil {
            boundary = next;
        } else {
            break;
        }
    }
    if boundary > base {
        Some(boundary)
    } else {
        None
    }
}

/// Decide a cor do texto e a cor de fundo/color-key com base na cor real da
/// barra de tarefas. Retorna `(texto, fundo)`.
fn compute_colors() -> (COLORREF, COLORREF) {
    const THEMES: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize";
    const DWM: &str = "Software\\Microsoft\\Windows\\DWM";

    // Quando "mostrar cor de destaque na barra" esta ligado, a barra usa a
    // accent color do DWM; usamos a luminancia dela para escolher texto claro
    // ou escuro e como cor de mistura das bordas.
    let prevalence = unsafe { read_hkcu_dword(THEMES, "ColorPrevalence") }.unwrap_or(0);
    if prevalence != 0 {
        if let Some(accent) = unsafe { read_hkcu_dword(DWM, "AccentColor") } {
            // AccentColor e' 0xAABBGGRR; os 24 bits baixos ja sao 0x00BBGGRR (COLORREF).
            let bar = COLORREF(accent & 0x00FF_FFFF);
            let text = if luminance(bar) > 0.5 {
                rgb(0, 0, 0)
            } else {
                rgb(255, 255, 255)
            };
            return (text, bar);
        }
    }

    // Sem accent na barra: usa o tema claro/escuro do sistema.
    let light = unsafe { read_hkcu_dword(THEMES, "SystemUsesLightTheme") }
        .map(|value| value != 0)
        .unwrap_or(false);
    if light {
        (rgb(0, 0, 0), rgb(243, 243, 243))
    } else {
        (rgb(255, 255, 255), rgb(32, 32, 32))
    }
}

/// Luminancia perceptual aproximada (0.0 a 1.0) de uma COLORREF (0x00BBGGRR).
fn luminance(color: COLORREF) -> f32 {
    let r = (color.0 & 0xFF) as f32;
    let g = ((color.0 >> 8) & 0xFF) as f32;
    let b = ((color.0 >> 16) & 0xFF) as f32;
    (0.299 * r + 0.587 * g + 0.114 * b) / 255.0
}

/// Converte o tamanho em pontos para pixels conforme o DPI (pt * dpi / 72).
fn font_pixel_height(dpi: u32) -> i32 {
    let pt = FONT_POINT.load(Ordering::Relaxed);
    ((pt * dpi as i32) + 36) / 72
}

fn get_font(dpi: u32) -> HFONT {
    let px = font_pixel_height(dpi);
    FONT_CACHE.with(|cache| {
        let mut map = cache.borrow_mut();
        if let Some(&font) = map.get(&px) {
            return font;
        }

        // Segoe UI, regular (FW_NORMAL).
        let face: Vec<u16> = "Segoe UI\0".encode_utf16().collect();
        let font = unsafe {
            CreateFontW(
                -px,
                0,
                0,
                0,
                400, // FW_NORMAL
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                CLEARTYPE_QUALITY,
                0,
                PCWSTR(face.as_ptr()),
            )
        };
        map.insert(px, font);
        font
    })
}

unsafe fn measure_text(text: &str, font: HFONT, scale: f32) -> i32 {
    let dc = CreateCompatibleDC(None);
    let old = SelectObject(dc, HGDIOBJ(font.0));
    let wide: Vec<u16> = text.encode_utf16().collect();
    let mut size = SIZE::default();
    if !wide.is_empty() {
        let _ = GetTextExtentPoint32W(dc, wide.as_slice(), &mut size);
    }
    SelectObject(dc, old);
    let _ = DeleteDC(dc);
    size.cx + (8.0 * scale) as i32
}

unsafe fn paint(hwnd: HWND) {
    let mut ps = PAINTSTRUCT::default();
    let hdc = BeginPaint(hwnd, &mut ps);

    let mut rect = RECT::default();
    let _ = GetClientRect(hwnd, &mut rect);
    let width = rect.right - rect.left;
    let height = rect.bottom - rect.top;

    if width > 0 && height > 0 {
        let id = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as usize;
        let (label, detail) = {
            let slots = lock_state();
            match slots.iter().find(|slot| slot.id == id) {
                Some(slot) => (slot.label.clone(), slot.detail.clone()),
                None => (String::new(), String::new()),
            }
        };

        // Double buffering para evitar flicker.
        let mem = CreateCompatibleDC(Some(hdc));
        let bitmap = CreateCompatibleBitmap(hdc, width, height);
        let old_bitmap = SelectObject(mem, HGDIOBJ(bitmap.0));

        // Cor de fundo/color-key amostrada da barra (mesma usada no color-key da
        // janela); o texto fica preto em barra clara e branco em barra escura.
        let key = {
            let stored = KEY_COLORS.with(|cache| {
                cache
                    .borrow()
                    .get(&(hwnd.0 as isize))
                    .copied()
                    .unwrap_or(CLR_INVALID)
            });
            if stored == CLR_INVALID {
                compute_colors().1
            } else {
                COLORREF(stored)
            }
        };
        // Cor da fonte: a configurada, ou automatica (preto em barra clara,
        // branco em barra escura). O ClearType mistura contra `key` (cor real da
        // barra), entao a cor escolhida fica nitida.
        let text = font_color_override().unwrap_or_else(|| {
            if luminance(key) > 0.5 {
                rgb(0, 0, 0)
            } else {
                rgb(255, 255, 255)
            }
        });
        let brush = CreateSolidBrush(key);
        let full = RECT {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
        };
        FillRect(mem, &full, brush);
        let _ = DeleteObject(HGDIOBJ(brush.0));

        let dpi = {
            let value = GetDpiForWindow(hwnd);
            if value == 0 {
                96
            } else {
                value
            }
        };
        let font = get_font(dpi);
        let old_font = SelectObject(mem, HGDIOBJ(font.0));
        SetBkMode(mem, TRANSPARENT);
        SetTextColor(mem, text);

        // Empilha as duas linhas coladas (altura real da fonte) e centraliza o
        // bloco verticalmente na barra, em vez de dividir a altura em metades.
        let mut line_size = SIZE::default();
        let probe = [b'0' as u16];
        let _ = GetTextExtentPoint32W(mem, &probe, &mut line_size);
        let line_h = line_size.cy.max(1);
        let line_gap = dpi as i32 / 96; // ~1px: vao total ~8px entre as linhas
        let block_h = line_h * 2 + line_gap;
        let top = ((height - block_h) / 2).max(0);
        let mut rect_label = RECT {
            left: 0,
            top,
            right: width,
            bottom: top + line_h,
        };
        let mut rect_detail = RECT {
            left: 0,
            top: top + line_h + line_gap,
            right: width,
            bottom: top + block_h,
        };
        let mut label_w: Vec<u16> = label.encode_utf16().collect();
        let mut detail_w: Vec<u16> = detail.encode_utf16().collect();
        let format = DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX;
        DrawTextW(mem, label_w.as_mut_slice(), &mut rect_label, format);
        DrawTextW(mem, detail_w.as_mut_slice(), &mut rect_detail, format);

        SelectObject(mem, old_font);
        let _ = BitBlt(hdc, 0, 0, width, height, Some(mem), 0, 0, SRCCOPY);
        SelectObject(mem, old_bitmap);
        let _ = DeleteObject(HGDIOBJ(bitmap.0));
        let _ = DeleteDC(mem);
    }

    let _ = EndPaint(hwnd, &ps);
}

unsafe fn read_hkcu_dword(subkey: &str, value_name: &str) -> Option<u32> {
    let subkey_w: Vec<u16> = subkey.encode_utf16().chain(std::iter::once(0)).collect();
    let value_w: Vec<u16> = value_name
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut data: u32 = 0;
    let mut size: u32 = 4;
    let error = RegGetValueW(
        HKEY_CURRENT_USER,
        PCWSTR(subkey_w.as_ptr()),
        PCWSTR(value_w.as_ptr()),
        RRF_RT_REG_DWORD,
        None,
        Some(&mut data as *mut u32 as *mut c_void),
        Some(&mut size),
    );
    if error.0 == 0 {
        Some(data)
    } else {
        None
    }
}

/// Mostra o menu de contexto (mesmos itens do tray) na posicao do cursor e
/// dispara o callback com o item escolhido. Cria uma janela-dona top-level
/// invisivel: `TrackPopupMenu` precisa de uma janela em foreground para fechar
/// ao clicar fora, e o widget e' uma janela-filha (nao pode ser foreground).
/// Tambem usada pelo widget da area de trabalho (clique direito), via lib.rs.
pub unsafe fn show_context_menu() {
    let menu = match CreatePopupMenu() {
        Ok(handle) => handle,
        Err(_) => return,
    };

    let paused = PAUSED.load(Ordering::Relaxed);
    let pause_label = if paused {
        w!("Retomar envio")
    } else {
        w!("Pausar envio")
    };
    let _ = AppendMenuW(menu, MF_STRING, CMD_OPEN_APP, w!("Abrir"));
    let _ = AppendMenuW(menu, MF_STRING, CMD_OPEN_CONFIG, w!("Abrir config.json"));
    let _ = AppendMenuW(menu, MF_STRING, CMD_OPEN_LOGS, w!("Abrir pasta de logs"));
    let _ = AppendMenuW(menu, MF_STRING, CMD_TOGGLE_PAUSE, pause_label);
    let _ = AppendMenuW(
        menu,
        MF_STRING,
        CMD_CHECK_UPDATES,
        w!("Buscar atualizações"),
    );
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    let _ = AppendMenuW(menu, MF_STRING, CMD_QUIT, w!("Sair"));

    let mut point = POINT::default();
    let _ = GetCursorPos(&mut point);

    // Janela-dona invisivel (1x1, transparente) so' para ancorar o menu.
    let owner = match CreateWindowExW(
        WS_EX_LAYERED | WS_EX_TOOLWINDOW,
        CLASS_NAME,
        PCWSTR::null(),
        WS_POPUP,
        point.x,
        point.y,
        1,
        1,
        None,
        None,
        Some(module_handle()),
        None,
    ) {
        Ok(handle) => handle,
        Err(_) => {
            let _ = DestroyMenu(menu);
            return;
        }
    };
    let _ = SetLayeredWindowAttributes(owner, COLORREF(0), 0, LWA_ALPHA);
    let _ = ShowWindow(owner, SW_SHOW);
    let _ = SetForegroundWindow(owner);

    let chosen = TrackPopupMenu(
        menu,
        TPM_RETURNCMD | TPM_RIGHTBUTTON,
        point.x,
        point.y,
        Some(0),
        owner,
        None,
    );
    // Truque classico (KB135788) para o menu fechar corretamente.
    let _ = PostMessageW(Some(owner), WM_NULL, WPARAM(0), LPARAM(0));
    let _ = DestroyMenu(menu);
    let _ = DestroyWindow(owner);

    if let Some(id) = menu_command_id(chosen.0 as usize) {
        if let Some(callback) = ON_MENU_COMMAND.get() {
            callback(id);
        }
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_PAINT => {
            paint(hwnd);
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_APP_UPDATE => {
            let _ = InvalidateRect(Some(hwnd), None, true);
            LRESULT(0)
        }
        WM_APP_LAYOUT => {
            let bar_hwnds: Vec<isize> = BARS.with(|bars| bars.borrow().keys().copied().collect());
            for raw in bar_hwnds {
                let taskbar = HWND(raw as *mut c_void);
                if IsWindow(Some(taskbar)).as_bool() {
                    position_widgets(taskbar);
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            // Clique no widget: abre a janela do app (mesma acao do clique no tray).
            if let Some(callback) = ON_ACTIVATE.get() {
                callback();
            }
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            // Clique direito: abre o menu do app (mesmos itens do tray).
            show_context_menu();
            LRESULT(0)
        }
        WM_SETCURSOR => {
            // Mantem a seta padrao sobre o widget. Sem isto, como a classe nao tem
            // cursor, o DefWindowProc repassa o WM_SETCURSOR para a barra (outro
            // processo) e o cursor pode virar ampulheta. Tratamos aqui e
            // retornamos TRUE para encerrar o processamento.
            if let Ok(cursor) = LoadCursorW(None, IDC_ARROW) {
                let _ = SetCursor(Some(cursor));
            }
            LRESULT(1)
        }
        WM_DESTROY => {
            let id = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as usize;
            let raw = hwnd.0 as isize;
            KEY_COLORS.with(|cache| {
                cache.borrow_mut().remove(&raw);
            });
            BARS.with(|bars| {
                for bar in bars.borrow_mut().values_mut() {
                    if bar.widgets.get(&id).copied() == Some(raw) {
                        bar.widgets.remove(&id);
                    }
                }
            });
            let mut slots = lock_state();
            if let Some(slot) = slots.iter_mut().find(|s| s.id == id) {
                slot.hwnds.retain(|&h| h != raw);
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monitor_filter_principal_aceita_apenas_primario() {
        let filtro = MonitorFilter::Principal;
        assert!(filtro.matches(r"\\.\DISPLAY1", true));
        assert!(!filtro.matches(r"\\.\DISPLAY2", false));
    }

    #[test]
    fn monitor_filter_todos_aceita_qualquer_monitor() {
        let filtro = MonitorFilter::Todos;
        assert!(filtro.matches(r"\\.\DISPLAY1", true));
        assert!(filtro.matches(r"\\.\DISPLAY2", false));
        assert!(filtro.matches(r"\\.\DISPLAY3", false));
    }

    #[test]
    fn monitor_filter_selecionados_compara_sem_diferenciar_caixa() {
        let filtro = MonitorFilter::Selecionados(vec![
            r"\\.\DISPLAY1".to_string(),
            r"\\.\display3".to_string(),
        ]);
        assert!(filtro.matches(r"\\.\display1", true));
        assert!(!filtro.matches(r"\\.\DISPLAY2", false));
        assert!(filtro.matches(r"\\.\DISPLAY3", false));

        let vazio = MonitorFilter::Selecionados(Vec::new());
        assert!(!vazio.matches(r"\\.\DISPLAY1", true));
    }

    #[test]
    fn is_class_name_identifica_barras_windows() {
        let primary: Vec<u16> = "Shell_TrayWnd".encode_utf16().collect();
        let secondary: Vec<u16> = "Shell_SecondaryTrayWnd".encode_utf16().collect();
        let other: Vec<u16> = "Button".encode_utf16().collect();

        assert!(is_class_name(&primary, "Shell_TrayWnd"));
        assert!(!is_class_name(&primary, "Shell_SecondaryTrayWnd"));
        assert!(is_class_name(&secondary, "Shell_SecondaryTrayWnd"));
        assert!(!is_class_name(&other, "Shell_TrayWnd"));
    }
}
