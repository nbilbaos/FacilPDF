use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender};
use egui::{Color32, NumExt, RichText, Stroke, TextureHandle, Vec2, Visuals};

use rfd::FileDialog;

use std::os::windows::process::CommandExt;

use crate::pdf_renderer::{
    LinkItem, LinkTarget, OutlineItem, RenderCommand, RenderResponse, RenderSettings, SearchMatch,
    start_renderer_thread,
};

/// Bandera de creación de proceso en Windows para no abrir una ventana de consola.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Paleta de colores semánticos de la interfaz, con variante oscura y clara.
/// Centralizar los colores aquí permite cambiar de tema sin tocar cada widget.
#[derive(Clone, Copy)]
struct Palette {
    bg: Color32,          // fondo de barras y paneles (tono profundo)
    surface: Color32,     // tarjetas, botones, miniaturas
    surface_hi: Color32,  // bordes/realces de superficie
    viewport: Color32,    // fondo del área central tras las hojas
    text: Color32,        // texto principal
    text_weak: Color32,   // texto secundario
    text_faint: Color32,  // texto terciario
    text_soft: Color32,   // texto suave (listas)
    accent: Color32,      // acento principal (índigo)
    accent_hi: Color32,   // acento secundario
    accent_text: Color32, // texto de acento (títulos, nombre de archivo)
}

impl Palette {
    fn dark() -> Self {
        Self {
            bg: Color32::from_rgb(15, 23, 42),
            surface: Color32::from_rgb(30, 41, 59),
            surface_hi: Color32::from_rgb(51, 65, 85),
            viewport: Color32::from_rgb(9, 13, 26),
            text: Color32::from_rgb(226, 232, 240),
            text_weak: Color32::from_rgb(148, 163, 184),
            text_faint: Color32::from_rgb(100, 116, 139),
            text_soft: Color32::from_rgb(203, 213, 225),
            accent: Color32::from_rgb(79, 70, 229),
            accent_hi: Color32::from_rgb(99, 102, 241),
            accent_text: Color32::from_rgb(165, 180, 252),
        }
    }

    fn light() -> Self {
        Self {
            bg: Color32::from_rgb(241, 245, 249),
            surface: Color32::from_rgb(255, 255, 255),
            surface_hi: Color32::from_rgb(203, 213, 225),
            viewport: Color32::from_rgb(203, 213, 225),
            text: Color32::from_rgb(15, 23, 42),
            text_weak: Color32::from_rgb(71, 85, 105),
            text_faint: Color32::from_rgb(100, 116, 139),
            text_soft: Color32::from_rgb(51, 65, 85),
            accent: Color32::from_rgb(79, 70, 229),
            accent_hi: Color32::from_rgb(99, 102, 241),
            accent_text: Color32::from_rgb(67, 56, 202),
        }
    }

    fn for_mode(dark: bool) -> Self {
        if dark { Self::dark() } else { Self::light() }
    }
}

/// Construye los `Visuals` de egui (widgets estándar) para el tema indicado, conservando el acento índigo.
fn build_visuals(dark: bool) -> Visuals {
    let pal = Palette::for_mode(dark);
    let mut visuals = if dark { Visuals::dark() } else { Visuals::light() };

    visuals.panel_fill = pal.bg;
    visuals.window_fill = pal.surface;
    visuals.widgets.noninteractive.bg_fill = pal.surface;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, pal.surface_hi);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, pal.text);
    visuals.widgets.inactive.bg_fill = pal.surface;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, pal.surface_hi);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, pal.text);
    visuals.widgets.hovered.bg_fill = pal.accent;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, pal.accent_hi);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0, Color32::WHITE);
    visuals.widgets.active.bg_fill = Color32::from_rgb(67, 56, 202);
    visuals.widgets.active.bg_stroke = Stroke::new(1.0, pal.accent);
    visuals.widgets.active.fg_stroke = Stroke::new(1.0, Color32::WHITE);
    visuals
}

/// Pestaña activa de la barra lateral.
#[derive(PartialEq, Clone, Copy, Debug)]
pub enum SidebarTab {
    /// Lista de páginas del documento.
    Pages,
    /// Índice / marcadores del documento.
    Outline,
}

/// Modos de ajuste de escala para la visualización del PDF.
#[derive(PartialEq, Clone, Copy, Debug)]
pub enum ScaleMode {
    /// Zoom libre configurado por el usuario (en porcentaje).
    Free,
    /// Ajustar la página para que llene el ancho disponible de la pantalla.
    FitToWidth,
    /// Ajustar la página para que se vea completa (ancho y alto).
    FitToPage,
}

/// Número máximo de páginas renderizadas que se mantienen en GPU simultáneamente.
/// Acota el uso de memoria de vídeo mientras permite navegar instantáneamente entre
/// páginas vecinas ya vistas (prefetch).
const PAGE_CACHE_CAPACITY: usize = 12;

/// Tiempo (ms) sin cambios de zoom tras el cual se solicita un re-render nítido.
/// Durante el zoom interactivo se reescala en GPU la textura existente (instantáneo)
/// y solo se re-renderiza a resolución plena cuando el usuario se detiene.
const RENDER_DEBOUNCE_MS: u128 = 120;

/// Escala del render de previsualización (baja resolución) usado por el render progresivo.
const PREVIEW_SCALE: f32 = 0.4;

/// Número máximo de archivos recientes que se recuerdan.
const MAX_RECENT_FILES: usize = 12;

// Claves de almacenamiento persistente (eframe Storage).
const STORAGE_KEY_RECENT: &str = "recent_files";
const STORAGE_KEY_LAST_PAGES: &str = "last_pages";
const STORAGE_KEY_DARK: &str = "dark_mode";

/// Una página renderizada y cacheada en la GPU, junto con los parámetros exactos
/// con los que fue generada (clave de validez del caché).
struct CachedPage {
    page_index: usize,
    scale: f32,
    settings: RenderSettings,
    texture: TextureHandle,
}

/// Compara dos escalas con tolerancia para evitar re-renders por diferencias ínfimas de coma flotante.
fn scale_eq(a: f32, b: f32) -> bool {
    (a - b).abs() < 0.01
}

/// Estado y lógica principal de la aplicación GUI del Lector de PDF.
pub struct PdfReaderApp {
    // Canales para comunicarse con el hilo de renderizado asíncrono
    tx_cmd: Sender<RenderCommand>,
    rx_res: Receiver<RenderResponse>,

    // Información del archivo abierto
    file_path: Option<PathBuf>,
    total_pages: usize,
    page_sizes: Vec<(f32, f32)>, // Ancho, alto en puntos (puntos = 1/72 pulgada)
    current_page: usize,

    // Parámetros de visualización
    scale: f32,
    scale_mode: ScaleMode,
    rotation: i32, // 0, 90, 180, 270 grados

    // Momento del último cambio de zoom pendiente de re-render (debounce de zoom fluido).
    scale_dirty_since: Option<std::time::Instant>,

    // Caché LRU de páginas renderizadas (la más reciente al frente). Evita re-renderizar
    // al volver a páginas ya vistas y habilita el prefetch de páginas vecinas.
    page_cache: VecDeque<CachedPage>,
    // Peticiones de render en vuelo, con sus parámetros, para no duplicar trabajo
    // entre fotogramas mientras el hilo de render aún está ocupado.
    inflight: Vec<(usize, f32, RenderSettings)>,

    // Estado del renderizador en segundo plano
    is_rendering: bool,
    render_duration_ms: u128,
    error_message: Option<String>,

    // Campo de texto temporal para escribir el número de página al que ir
    page_input_buffer: String,
    
    // Ancho de la barra lateral izquierda
    sidebar_width: f32,
    show_sidebar: bool,
    sidebar_tab: SidebarTab,

    // Scroll continuo: petición de desplazar la vista a una página concreta.
    scroll_to_page: Option<usize>,
    // Desplazamiento vertical forzado en el próximo frame (zoom centrado en el cursor).
    pending_scroll_offset: Option<f32>,
    // Estado del scroll del frame anterior (para anclar el zoom al cursor).
    last_offset: Vec2,
    last_viewport: egui::Rect,

    // Índice / marcadores del documento (vacío si el PDF no tiene).
    outline: Vec<OutlineItem>,

    // Estado de la búsqueda de texto.
    show_search: bool,
    search_query: String,
    search_committed: String, // consulta cuyos resultados se muestran
    search_matches: Vec<SearchMatch>,
    search_current: usize, // índice de la coincidencia activa
    search_focus_request: bool, // pedir foco al campo de búsqueda en el próximo frame
    search_pending: bool, // búsqueda enviada, esperando resultados

    // Enlaces por página (clave: índice de página) y peticiones ya enviadas.
    links_cache: HashMap<usize, Vec<LinkItem>>,
    links_requested: HashSet<usize>,

    // Miniaturas por página (clave: índice de página) y peticiones ya enviadas.
    thumb_cache: HashMap<usize, TextureHandle>,
    thumb_requested: HashSet<usize>,

    // Panel de configuración (engranaje)
    show_settings: bool,
    settings: RenderSettings,

    // Tema oscuro (true) o claro (false), persistido entre sesiones.
    dark_mode: bool,

    // Último título de ventana enviado (para no reenviar el comando cada frame).
    last_title: String,

    // Factor de escala de la pantalla (pixels_per_point), para renderizar a densidad física real.
    pixels_per_point: f32,

    // Trabajos de impresión en curso: directorio temporal -> ruta del PDF.
    print_jobs: HashMap<PathBuf, PathBuf>,
    print_seq: u64, // secuencia para nombrar directorios temporales únicos
    print_preparing: bool, // renderizando páginas para imprimir

    // Archivos abiertos recientemente (el más reciente primero), persistidos entre sesiones.
    recent_files: Vec<PathBuf>,
    // Última página vista por documento (clave: ruta), persistida entre sesiones.
    last_pages: HashMap<String, usize>,

    // Estado del banner de fallback de impresión
    print_fallback_active: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl PdfReaderApp {
    /// Inicializa el estado de la aplicación y configura los estilos visuales modernos.
    /// `initial_file` es un PDF a abrir al arrancar (p. ej. pasado por línea de comandos).
    pub fn new(cc: &eframe::CreationContext<'_>, initial_file: Option<PathBuf>) -> Self {
        // Restaurar el tema persistido (oscuro por defecto) y aplicar los estilos de egui.
        let dark_mode = cc
            .storage
            .and_then(|s| s.get_string(STORAGE_KEY_DARK))
            .map(|v| v != "false")
            .unwrap_or(true);
        cc.egui_ctx.set_visuals(build_visuals(dark_mode));

        // Iniciar el hilo de renderizado, pasándole el contexto de egui para que pueda
        // solicitar repintados en cuanto haya páginas listas.
        let (tx_cmd, rx_res) = start_renderer_thread(cc.egui_ctx.clone());

        // Restaurar estado persistido (archivos recientes y última página por documento).
        let (recent_files, last_pages) = load_persisted_state(cc.storage);

        let mut app = Self {
            tx_cmd,
            rx_res,
            file_path: None,
            total_pages: 0,
            page_sizes: Vec::new(),
            current_page: 0,
            scale: 1.0,
            scale_mode: ScaleMode::Free,
            rotation: 0,
            scale_dirty_since: None,
            page_cache: VecDeque::new(),
            inflight: Vec::new(),
            is_rendering: false,
            render_duration_ms: 0,
            error_message: None,
            page_input_buffer: String::new(),
            sidebar_width: 220.0,
            show_sidebar: true,
            sidebar_tab: SidebarTab::Pages,
            scroll_to_page: None,
            pending_scroll_offset: None,
            last_offset: Vec2::ZERO,
            last_viewport: egui::Rect::NOTHING,
            outline: Vec::new(),
            show_search: false,
            search_query: String::new(),
            search_committed: String::new(),
            search_matches: Vec::new(),
            search_current: 0,
            search_focus_request: false,
            search_pending: false,
            links_cache: HashMap::new(),
            links_requested: HashSet::new(),
            thumb_cache: HashMap::new(),
            thumb_requested: HashSet::new(),
            show_settings: false,
            settings: RenderSettings::default(),
            dark_mode,
            last_title: String::new(),
            pixels_per_point: 1.0,
            print_jobs: HashMap::new(),
            print_seq: 0,
            print_preparing: false,
            recent_files,
            last_pages,
            print_fallback_active: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        };

        // Abrir el archivo inicial si se proporcionó (asociación de archivo / argumento CLI).
        if let Some(path) = initial_file {
            app.load_pdf(path);
        }

        app
    }

    /// Carga un archivo PDF enviando la ruta al hilo del renderizador.
    pub fn load_pdf(&mut self, path: PathBuf) {
        self.error_message = None;
        self.is_rendering = true;
        self.file_path = Some(path.clone());
        self.push_recent_file(&path);
        let _ = self.tx_cmd.send(RenderCommand::LoadDocument { path });
    }

    /// Inserta una ruta al frente de la lista de recientes, sin duplicados y acotada.
    fn push_recent_file(&mut self, path: &PathBuf) {
        self.recent_files.retain(|p| p != path);
        self.recent_files.insert(0, path.clone());
        self.recent_files.truncate(MAX_RECENT_FILES);
    }

    /// Devuelve la página guardada para el documento actual, si existe y es válida.
    fn saved_page_for_current(&self) -> Option<usize> {
        let path = self.file_path.as_ref()?;
        let key = path.to_string_lossy().to_string();
        self.last_pages
            .get(&key)
            .copied()
            .filter(|&p| p < self.total_pages)
    }

    /// Registra la página actual como "última vista" del documento abierto.
    fn remember_current_page(&mut self) {
        if let Some(ref path) = self.file_path {
            self.last_pages
                .insert(path.to_string_lossy().to_string(), self.current_page);
        }
    }

    /// Prepara la impresión: solicita al hilo de PDFium (única instancia del proceso) que
    /// renderice todas las páginas a PNG. Al estar listas (`PrintReady`) se lanza el diálogo
    /// de impresión de Windows. Así se evita crear una segunda instancia de PDFium, que rompía
    /// la librería al destruirse y dejaba la impresión sin funcionar.
    pub fn print_document(&mut self) {
        let Some(path) = self.file_path.clone() else { return };
        println!("[PdfReaderApp] Preparando impresión de: {:?}", path);
        self.print_fallback_active.store(false, std::sync::atomic::Ordering::Relaxed);

        self.print_seq += 1;
        let dir = std::env::temp_dir()
            .join(format!("facilpdf_print_{}_{}", std::process::id(), self.print_seq));
        if let Err(e) = std::fs::create_dir_all(&dir) {
            eprintln!("[PdfReaderApp] No se pudo crear el directorio temporal: {:?}", e);
            return;
        }

        self.print_jobs.insert(dir.clone(), path);
        self.print_preparing = true;
        let _ = self.tx_cmd.send(RenderCommand::RenderForPrint { dir });
    }

    /// Lanza, en un hilo aparte, el diálogo de impresión de Windows con las imágenes ya
    /// renderizadas en `temp_dir` (no toca PDFium). Limpia el directorio temporal al terminar.
    fn launch_windows_print(
        path_clone: PathBuf,
        temp_dir: PathBuf,
        page_count: usize,
        print_fallback_active: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) {
        std::thread::spawn(move || {
            let trigger_fallback = |path_p: &std::path::Path, fallback_active: &std::sync::Arc<std::sync::atomic::AtomicBool>| {
                let open_output = std::process::Command::new("powershell")
                    .creation_flags(CREATE_NO_WINDOW)
                    .args([
                        "-NoProfile",
                        "-Command",
                        &format!(
                            "Start-Process -FilePath '{}'",
                            path_p.to_string_lossy().replace('\'', "''")
                        ),
                    ])
                    .output();

                if matches!(open_output, Ok(ref o) if o.status.success()) {
                    println!("[PdfReaderApp] Fallback ejecutado: documento abierto en el visor predeterminado.");
                    fallback_active.store(true, std::sync::atomic::Ordering::Relaxed);
                } else {
                    eprintln!("[PdfReaderApp] Error: el fallback también falló al abrir el documento.");
                }
            };

                // 3. Escribir el script de PowerShell a print.ps1 en el directorio temporal
                let script_path = temp_dir.join("print.ps1");
                let script_content = r#"param(
    [string]$ImageFolder,
    [int]$PageCount
)

Add-Type -AssemblyName System.Drawing
Add-Type -AssemblyName System.Windows.Forms

# Crear el PrintDialog
$printDialog = New-Object System.Windows.Forms.PrintDialog
$printDialog.AllowSomePages = $true
$printDialog.PrinterSettings.MinimumPage = 1
$printDialog.PrinterSettings.MaximumPage = $PageCount
$printDialog.PrinterSettings.FromPage = 1
$printDialog.PrinterSettings.ToPage = $PageCount

# Forzar el PrintDialog al frente creando un formulario propietario oculto y minimizado
$tempForm = New-Object System.Windows.Forms.Form
$tempForm.Width = 1
$tempForm.Height = 1
$tempForm.StartPosition = [System.Windows.Forms.FormStartPosition]::CenterScreen
$tempForm.WindowState = [System.Windows.Forms.FormWindowState]::Minimized
$tempForm.ShowInTaskbar = $false
$tempForm.Show()
$tempForm.Activate()

$result = $printDialog.ShowDialog($tempForm)
$tempForm.Dispose()

if ($result -eq [System.Windows.Forms.DialogResult]::OK) {
    $printerSettings = $printDialog.PrinterSettings
    
    # Crear el PrintDocument
    $printDoc = New-Object System.Drawing.Printing.PrintDocument
    $printDoc.PrinterSettings = $printerSettings
    
    # Determinar el rango de páginas a imprimir
    $startPage = 1
    $endPage = $PageCount
    if ($printerSettings.PrintRange -eq [System.Drawing.Printing.PrintRange]::SomePages) {
        $startPage = $printerSettings.FromPage
        $endPage = $printerSettings.ToPage
    }
    
    $currentPage = $startPage
    
    # Agregar manejador del evento PrintPage
    $printDoc.Add_PrintPage({
        param($sender, $eventArgs)
        
        $imagePath = Join-Path $ImageFolder "page_$($currentPage - 1).png"
        if (Test-Path $imagePath) {
            $bitmap = [System.Drawing.Image]::FromFile($imagePath)
            
            # Ajustar la imagen a los márgenes manteniendo la relación de aspecto original
            $marginBounds = $eventArgs.MarginBounds
            
            $imgWidth = $bitmap.Width
            $imgHeight = $bitmap.Height
            
            $printableWidth = $marginBounds.Width
            $printableHeight = $marginBounds.Height
            
            $ratioX = $printableWidth / $imgWidth
            $ratioY = $printableHeight / $imgHeight
            $ratio = [Math]::Min($ratioX, $ratioY)
            
            $fitWidth = $imgWidth * $ratio
            $fitHeight = $imgHeight * $ratio
            
            # Centrar la imagen dentro de los márgenes
            $posX = $marginBounds.Left + ($printableWidth - $fitWidth) / 2
            $posY = $marginBounds.Top + ($printableHeight - $fitHeight) / 2
            
            $destRect = New-Object System.Drawing.RectangleF($posX, $posY, $fitWidth, $fitHeight)
            
            # Dibujar la imagen
            $eventArgs.Graphics.DrawImage($bitmap, $destRect)
            
            $bitmap.Dispose()
        }
        
        # Avanzar el índice de página
        $script:currentPage++
        
        # Si hay más páginas, indicar al spooler que continúe
        $eventArgs.HasMorePages = ($script:currentPage -le $endPage)
    })
    
    # Ejecutar el trabajo de impresión
    try {
        $printDoc.Print()
        $printDoc.Dispose()
        exit 0
    } catch {
        $printDoc.Dispose()
        exit 2
    }
} else {
    exit 1
}
"#;

                if let Err(e) = std::fs::write(&script_path, script_content) {
                    eprintln!("[PdfReaderApp] Error al escribir script de impresión: {:?}", e);
                    let _ = std::fs::remove_dir_all(&temp_dir);
                    trigger_fallback(&path_clone, &print_fallback_active);
                    return;
                }
                
                // 4. Ejecutar PowerShell pasándole la carpeta de imágenes y el conteo de páginas
                println!("[PdfReaderApp] Lanzando diálogo de impresión nativo de Windows...");
                let output = std::process::Command::new("powershell")
                    .creation_flags(CREATE_NO_WINDOW)
                    .args([
                        "-NoProfile",
                        "-ExecutionPolicy",
                        "Bypass",
                        "-WindowStyle",
                        "Hidden",
                        "-File",
                        &script_path.to_string_lossy(),
                        "-ImageFolder",
                        &temp_dir.to_string_lossy(),
                        "-PageCount",
                        &page_count.to_string(),
                    ])
                    .output();
                    
                match output {
                    Ok(out) => {
                        let status_code = out.status.code().unwrap_or(-1);
                        if status_code == 0 {
                            println!("[PdfReaderApp] Proceso de impresión nativo completado con éxito.");
                        } else if status_code == 1 {
                            println!("[PdfReaderApp] El usuario canceló la impresión.");
                        } else {
                            eprintln!(
                                "[PdfReaderApp] El comando de impresión nativa falló con código {}. Stderr: {}. Iniciando fallback...",
                                status_code,
                                String::from_utf8_lossy(&out.stderr)
                            );
                            trigger_fallback(&path_clone, &print_fallback_active);
                        }
                    }
                    Err(e) => {
                        eprintln!("[PdfReaderApp] Error al ejecutar PowerShell para imprimir: {:?}. Iniciando fallback...", e);
                        trigger_fallback(&path_clone, &print_fallback_active);
                    }
                }
                
                // 5. Limpieza del directorio temporal
                println!("[PdfReaderApp] Limpiando archivos temporales...");
                if let Err(e) = std::fs::remove_dir_all(&temp_dir) {
                    eprintln!("[PdfReaderApp] Error al eliminar directorio temporal de impresión: {:?}", e);
                }
            });
    }

    /// Busca en el caché la posición de una página renderizada con los parámetros
    /// actuales (escala y ajustes). Devuelve su índice dentro del `VecDeque`.
    fn cache_index_for(&self, page: usize) -> Option<usize> {
        self.page_cache.iter().position(|c| {
            c.page_index == page && scale_eq(c.scale, self.scale) && c.settings == self.settings
        })
    }

    /// Devuelve la mejor textura disponible para una página: la de escala exacta si existe,
    /// o la de escala más cercana (que la GPU reescalará al vuelo). Permite mostrar la página
    /// instantáneamente durante el zoom mientras llega el render nítido definitivo.
    fn best_texture_for(&self, page: usize) -> Option<TextureHandle> {
        let mut best: Option<(f32, &CachedPage)> = None;
        for c in &self.page_cache {
            if c.page_index == page && c.settings == self.settings {
                if scale_eq(c.scale, self.scale) {
                    return Some(c.texture.clone()); // coincidencia exacta
                }
                let dist = (c.scale - self.scale).abs();
                if best.map_or(true, |(d, _)| dist < d) {
                    best = Some((dist, c));
                }
            }
        }
        best.map(|(_, c)| c.texture.clone())
    }

    /// Fija la escala de visualización (con límites) y marca un re-render diferido (debounce).
    /// No renderiza de inmediato: el zoom se ve al instante reescalando la textura cacheada.
    fn set_display_scale(&mut self, new_scale: f32) {
        let clamped = new_scale.clamp(0.1, 5.0);
        if !scale_eq(clamped, self.scale) {
            self.scale = clamped;
            self.scale_dirty_since = Some(std::time::Instant::now());
            // Señalar que la vista nítida a esta escala aún está pendiente.
            self.is_rendering = self.cache_index_for(self.current_page).is_none();
        }
    }

    /// Solicita el render de una página a la escala actual.
    fn request_page(&mut self, page: usize) {
        let scale = self.scale;
        self.request_page_at(page, scale);
    }

    /// Solicita el render de una página a una escala concreta, salvo que ya esté cacheada
    /// o en vuelo con esos parámetros. Es la única vía para encolar trabajo en el hilo de render.
    fn request_page_at(&mut self, page: usize, scale: f32) {
        if page >= self.total_pages {
            return;
        }
        let cached = self
            .page_cache
            .iter()
            .any(|c| c.page_index == page && scale_eq(c.scale, scale) && c.settings == self.settings);
        let inflight = self
            .inflight
            .iter()
            .any(|(p, s, set)| *p == page && scale_eq(*s, scale) && *set == self.settings);
        if cached || inflight {
            return;
        }
        self.inflight.push((page, scale, self.settings));
        let _ = self.tx_cmd.send(RenderCommand::RenderPage {
            page_index: page,
            scale,
            settings: self.settings,
            dpi: self.pixels_per_point,
        });
    }

    /// Inserta una página recién renderizada en el caché (al frente) y aplica la política LRU.
    fn insert_into_cache(&mut self, page: CachedPage) {
        // Eliminar cualquier entrada equivalente previa (misma página y parámetros).
        self.page_cache.retain(|c| {
            !(c.page_index == page.page_index
                && scale_eq(c.scale, page.scale)
                && c.settings == page.settings)
        });
        self.page_cache.push_front(page);
        while self.page_cache.len() > PAGE_CACHE_CAPACITY {
            self.page_cache.pop_back();
        }
    }

    /// Asegura que la página actual esté renderizada y precarga las vecinas para que
    /// la navegación sea instantánea. Promueve la página actual al frente del LRU.
    fn trigger_render(&mut self) {
        if self.total_pages == 0 {
            return;
        }
        let current = self.current_page;

        if let Some(idx) = self.cache_index_for(current) {
            // Ya está lista: promoverla al frente del LRU.
            if idx != 0 {
                if let Some(entry) = self.page_cache.remove(idx) {
                    self.page_cache.push_front(entry);
                }
            }
        } else {
            // Render progresivo: si no hay absolutamente nada que mostrar para esta página,
            // pedir primero una versión de baja resolución (rápida) que se verá al instante
            // reescalada mientras llega el render nítido a escala completa.
            if self.best_texture_for(current).is_none() {
                self.request_page_at(current, PREVIEW_SCALE);
            }
            self.request_page(current);
        }

        // Prefetch de la página siguiente y anterior con los parámetros actuales.
        if current + 1 < self.total_pages {
            self.request_page(current + 1);
        }
        if current > 0 {
            self.request_page(current - 1);
        }

        // Pedir los enlaces de la página actual (una sola vez).
        if !self.links_cache.contains_key(&current) && self.links_requested.insert(current) {
            let _ = self.tx_cmd.send(RenderCommand::GetLinks { page_index: current });
        }

        self.is_rendering = self.cache_index_for(current).is_none();
    }

    /// Navega a una página específica: actualiza el estado y solicita desplazar la vista a ella
    /// (en el modo de scroll continuo).
    fn go_to_page(&mut self, page: usize) {
        if self.total_pages == 0 {
            return;
        }
        let target = page.at_most(self.total_pages - 1);
        self.current_page = target;
        self.page_input_buffer = (target + 1).to_string();
        self.scroll_to_page = Some(target);
        self.remember_current_page();
        self.trigger_render();
    }

    /// Paleta de colores del tema activo.
    fn palette(&self) -> Palette {
        Palette::for_mode(self.dark_mode)
    }

    /// Tamaño de una página en puntos, con la rotación actual aplicada (90/270 intercambian ejes).
    fn page_dim(&self, page: usize) -> Vec2 {
        let (w, h) = self.page_sizes.get(page).copied().unwrap_or((612.0, 792.0));
        if self.rotation == 90 || self.rotation == 270 {
            Vec2::new(h, w)
        } else {
            Vec2::new(w, h)
        }
    }

    /// Dibuja la lista de páginas como miniaturas, cargando perezosamente solo las visibles.
    fn show_pages_list(&mut self, ui: &mut egui::Ui) {
        // Altura fija por fila (miniatura + etiqueta + márgenes) para el scroll virtualizado.
        const THUMB_BOX_H: f32 = 200.0;
        const ROW_H: f32 = THUMB_BOX_H + 26.0;

        let pal = self.palette();
        let total = self.total_pages;
        let mut target: Option<usize> = None;

        egui::ScrollArea::vertical()
            .auto_shrink([false; 2])
            .show_rows(ui, ROW_H, total, |ui, row_range| {
                let avail_w = ui.available_width();
                for i in row_range {
                    // Pedir la miniatura de las páginas visibles (una sola vez).
                    if !self.thumb_cache.contains_key(&i) && self.thumb_requested.insert(i) {
                        let _ = self.tx_cmd.send(RenderCommand::RenderThumbnail { page_index: i });
                    }

                    let is_selected = i == self.current_page;
                    let frame_color = if is_selected { pal.accent_hi } else { pal.surface_hi };

                    let resp = egui::Frame::none()
                        .fill(pal.surface)
                        .stroke(Stroke::new(if is_selected { 2.0 } else { 1.0 }, frame_color))
                        .rounding(4.0)
                        .inner_margin(6.0)
                        .show(ui, |ui| {
                            ui.set_width(avail_w - 14.0);
                            ui.vertical_centered(|ui| {
                                match self.thumb_cache.get(&i) {
                                    Some(texture) => {
                                        let [tw, th] = texture.size();
                                        let aspect = tw as f32 / th.max(1) as f32;
                                        let mut h = THUMB_BOX_H;
                                        let mut w = h * aspect;
                                        let max_w = avail_w - 26.0;
                                        if w > max_w {
                                            w = max_w;
                                            h = w / aspect;
                                        }
                                        ui.add(
                                            egui::Image::new(texture)
                                                .fit_to_exact_size(Vec2::new(w, h)),
                                        );
                                    }
                                    None => {
                                        // Marcador de posición mientras se renderiza la miniatura.
                                        let (rect, _) = ui.allocate_exact_size(
                                            Vec2::new((avail_w - 26.0).min(150.0), THUMB_BOX_H),
                                            egui::Sense::hover(),
                                        );
                                        ui.painter().rect_filled(rect, 2.0, pal.bg);
                                        ui.painter().text(
                                            rect.center(),
                                            egui::Align2::CENTER_CENTER,
                                            "…",
                                            egui::FontId::proportional(20.0),
                                            pal.text_faint,
                                        );
                                    }
                                }
                                let color = if is_selected { pal.accent_text } else { pal.text_weak };
                                ui.label(RichText::new(format!("Página {}", i + 1)).size(11.0).color(color));
                            });
                        })
                        .response
                        .interact(egui::Sense::click());

                    if resp.clicked() {
                        target = Some(i);
                    }
                    if resp.hovered() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    ui.add_space(6.0);
                }
            });

        if let Some(page) = target {
            self.go_to_page(page);
        }
    }

    /// Dibuja el índice (marcadores) en la barra lateral, con sangría por nivel.
    fn show_outline(&mut self, ui: &mut egui::Ui) {
        // Clonar para evitar conflictos de préstamo al navegar al hacer clic.
        let items = self.outline.clone();
        let pal = self.palette();
        let mut target: Option<usize> = None;
        egui::ScrollArea::vertical()
            .auto_shrink([false; 2])
            .show(ui, |ui| {
                for item in &items {
                    ui.horizontal(|ui| {
                        ui.add_space(item.level as f32 * 14.0);
                        match item.page_index {
                            Some(page) => {
                                let is_current = page == self.current_page;
                                let color = if is_current { pal.accent_text } else { pal.text_soft };
                                let link = ui.add(
                                    egui::Label::new(RichText::new(&item.title).color(color))
                                        .sense(egui::Sense::click())
                                        .truncate(),
                                );
                                if link.clicked() {
                                    target = Some(page);
                                }
                                if link.hovered() {
                                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                }
                            }
                            None => {
                                ui.label(RichText::new(&item.title).color(pal.text_faint));
                            }
                        }
                    });
                    ui.add_space(2.0);
                }
            });
        if let Some(page) = target {
            self.go_to_page(page);
        }
    }

    /// Envía la consulta actual al hilo de render para buscarla en todo el documento.
    fn run_search(&mut self) {
        let query = self.search_query.trim().to_string();
        if query.is_empty() {
            self.search_matches.clear();
            self.search_committed.clear();
            self.search_pending = false;
            return;
        }
        self.search_pending = true;
        let _ = self.tx_cmd.send(RenderCommand::Search {
            query,
            match_case: false,
        });
    }

    /// Navega a la coincidencia siguiente (`forward = true`) o anterior, con envoltura circular.
    fn goto_search_match(&mut self, forward: bool) {
        if self.search_matches.is_empty() {
            return;
        }
        let n = self.search_matches.len();
        self.search_current = if forward {
            (self.search_current + 1) % n
        } else {
            (self.search_current + n - 1) % n
        };
        let page = self.search_matches[self.search_current].page_index;
        self.go_to_page(page);
    }

    /// Dibuja una página dentro de `page_rect`: sombra, hoja blanca y la textura (o un marcador
    /// mientras se renderiza), más los resaltados de búsqueda y la interacción de enlaces/paneo.
    fn draw_page(&mut self, ui: &mut egui::Ui, page_rect: egui::Rect, page: usize) {
        let painter = ui.painter().clone();

        // Sombra paralela sencilla bajo la hoja.
        painter.rect_filled(
            page_rect.translate(Vec2::new(0.0, 3.0)).expand(2.0),
            egui::Rounding::same(3.0),
            Color32::from_black_alpha(70),
        );
        // Hoja blanca con borde sutil.
        painter.rect(
            page_rect,
            egui::Rounding::same(2.0),
            Color32::WHITE,
            Stroke::new(1.0, Color32::from_rgb(226, 232, 240)),
        );

        match self.best_texture_for(page) {
            Some(texture) => {
                let mut img = egui::Image::new(&texture)
                    .fit_to_exact_size(page_rect.size())
                    .sense(egui::Sense::click_and_drag());
                if self.rotation > 0 {
                    let rads = (self.rotation as f32).to_radians();
                    img = img.rotate(rads, Vec2::new(0.5, 0.5));
                }
                let resp = ui.put(page_rect, img);

                if self.rotation == 0 {
                    if !self.search_matches.is_empty() {
                        self.draw_search_highlights(ui, page_rect, page);
                    }
                    self.handle_link_interaction(ui, &resp, page_rect, page);
                }

                // Arrastrar sobre la hoja desplaza el documento.
                if resp.dragged() {
                    ui.scroll_with_delta(resp.drag_delta());
                }
            }
            None => {
                painter.text(
                    page_rect.center(),
                    egui::Align2::CENTER_CENTER,
                    "Renderizando…",
                    egui::FontId::proportional(14.0),
                    Color32::from_rgb(148, 163, 184), // gris sobre la hoja blanca (igual en ambos temas)
                );
            }
        }
    }

    /// Dibuja rectángulos de resaltado sobre la página `page` para las coincidencias de búsqueda.
    /// `page_rect` es el rectángulo en pantalla donde se dibujó la imagen de la página.
    fn draw_search_highlights(&self, ui: &egui::Ui, page_rect: egui::Rect, page: usize) {
        // Tamaño nativo de la página en puntos (sin rotación; este método solo se usa con rotación 0).
        let (page_w, page_h) = match self.page_sizes.get(page) {
            Some(&(w, h)) if w > 0.0 && h > 0.0 => (w, h),
            _ => return,
        };
        let painter = ui.painter_at(page_rect);

        for (i, m) in self.search_matches.iter().enumerate() {
            if m.page_index != page {
                continue;
            }
            // Coordenadas PDF: origen abajo-izquierda. Convertir a pantalla (origen arriba-izquierda).
            let x0 = page_rect.left() + (m.left / page_w) * page_rect.width();
            let x1 = page_rect.left() + (m.right / page_w) * page_rect.width();
            let y0 = page_rect.top() + ((page_h - m.top) / page_h) * page_rect.height();
            let y1 = page_rect.top() + ((page_h - m.bottom) / page_h) * page_rect.height();
            let rect = egui::Rect::from_min_max(egui::pos2(x0, y0), egui::pos2(x1, y1))
                .expand(1.0);

            // La coincidencia activa se resalta en naranja; el resto en amarillo translúcido.
            let fill = if i == self.search_current {
                Color32::from_rgba_unmultiplied(255, 145, 0, 110)
            } else {
                Color32::from_rgba_unmultiplied(255, 230, 0, 80)
            };
            painter.rect_filled(rect, 1.0, fill);
        }
    }

    /// Detecta el enlace bajo el puntero sobre la página: cambia el cursor y, al hacer clic,
    /// navega (enlace interno) o abre la URL (enlace externo). `page_rect` es el rectángulo en
    /// pantalla de la imagen de la página. Solo se usa sin rotación.
    fn handle_link_interaction(
        &mut self,
        ui: &egui::Ui,
        resp: &egui::Response,
        page_rect: egui::Rect,
        page: usize,
    ) {
        let (page_w, page_h) = match self.page_sizes.get(page) {
            Some(&(w, h)) if w > 0.0 && h > 0.0 => (w, h),
            _ => return,
        };
        let Some(pos) = resp.hover_pos() else { return };

        // Buscar el enlace bajo el puntero (coordenadas en puntos PDF, origen abajo-izquierda).
        let mut hit: Option<LinkTarget> = None;
        if let Some(links) = self.links_cache.get(&page) {
            let px = (pos.x - page_rect.left()) / page_rect.width() * page_w;
            let py = page_h - (pos.y - page_rect.top()) / page_rect.height() * page_h;
            for link in links {
                if px >= link.left && px <= link.right && py >= link.bottom && py <= link.top {
                    hit = Some(link.target.clone());
                    break;
                }
            }
        }

        if let Some(target) = hit {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            if resp.clicked() {
                match target {
                    LinkTarget::Page(p) => self.go_to_page(p),
                    LinkTarget::Uri(uri) => open_external(&uri),
                }
            }
        }
    }

    /// Cierra la barra de búsqueda y limpia los resultados/resaltados.
    fn close_search(&mut self) {
        self.show_search = false;
        self.search_matches.clear();
        self.search_committed.clear();
        self.search_pending = false;
    }

    /// Abre el cuadro de diálogo nativo de Windows para seleccionar un PDF.
    fn open_file_dialog(&mut self) {
        if let Some(path) = FileDialog::new()
            .add_filter("Archivos PDF (*.pdf)", &["pdf"])
            .pick_file()
        {
            self.load_pdf(path);
        }
    }

    /// Maneja los atajos de teclado globales.
    fn handle_keyboard_shortcuts(&mut self, ctx: &egui::Context) {
        // ¿Hay un campo de texto enfocado? En tal caso no navegamos páginas con las flechas/espacio.
        let typing = ctx.memory(|m| m.focused().is_some());

        ctx.input(|i| {
            // Ctrl + O: Abrir archivo
            if i.modifiers.command && i.key_pressed(egui::Key::O) {
                self.open_file_dialog();
            }

            // Ctrl + P: Imprimir archivo
            if i.modifiers.command && i.key_pressed(egui::Key::P) {
                self.print_document();
            }

            // Ctrl + F: Abrir/enfocar la búsqueda
            if i.modifiers.command && i.key_pressed(egui::Key::F) && self.total_pages > 0 {
                self.show_search = true;
                self.search_focus_request = true;
            }

            if self.total_pages > 0 && !typing {
                // Flecha derecha, PageDown o espacio: Siguiente Página
                if i.key_pressed(egui::Key::ArrowRight) || i.key_pressed(egui::Key::PageDown) {
                    if self.current_page < self.total_pages - 1 {
                        self.go_to_page(self.current_page + 1);
                    }
                }
                // Flecha izquierda, PageUp o retroceso: Página Anterior
                if i.key_pressed(egui::Key::ArrowLeft) || i.key_pressed(egui::Key::PageUp) {
                    if self.current_page > 0 {
                        self.go_to_page(self.current_page - 1);
                    }
                }
                // Ctrl + '+' / '=': Zoom In
                if i.modifiers.command && (i.key_pressed(egui::Key::Plus) || i.key_pressed(egui::Key::Equals)) {
                    self.scale_mode = ScaleMode::Free;
                    self.set_display_scale(self.scale * 1.2);
                }
                // Ctrl + '-': Zoom Out
                if i.modifiers.command && i.key_pressed(egui::Key::Minus) {
                    self.scale_mode = ScaleMode::Free;
                    self.set_display_scale(self.scale / 1.2);
                }
            }
        });
    }

    /// Detecta y carga archivos arrastrados y soltados en la ventana.
    fn handle_drag_and_drop(&mut self, ctx: &egui::Context) {
        ctx.input(|i| {
            if !i.raw.dropped_files.is_empty() {
                if let Some(ref path) = i.raw.dropped_files[0].path {
                    if path.extension().map_or(false, |ext| ext.eq_ignore_ascii_case("pdf")) {
                        self.load_pdf(path.clone());
                    }
                }
            }
        });
    }
}

impl eframe::App for PdfReaderApp {
    /// Persiste el estado de la aplicación (recientes y última página por documento).
    /// eframe lo llama periódicamente y al cerrar.
    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        self.remember_current_page();
        storage.set_string(STORAGE_KEY_RECENT, serialize_recent(&self.recent_files));
        storage.set_string(STORAGE_KEY_LAST_PAGES, serialize_last_pages(&self.last_pages));
        storage.set_string(STORAGE_KEY_DARK, self.dark_mode.to_string());
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // 1. Recibir y procesar eventos del hilo de segundo plano
        let mut pending_pages = Vec::new();
        let mut doc_loaded = None;
        let mut render_error = None;
        let mut search_results: Option<(String, Vec<SearchMatch>)> = None;

        while let Ok(response) = self.rx_res.try_recv() {
            match response {
                RenderResponse::DocumentLoaded { total_pages, page_sizes, outline } => {
                    doc_loaded = Some((total_pages, page_sizes, outline));
                }
                RenderResponse::PageRendered { page_index, scale, settings, image, duration_ms } => {
                    pending_pages.push((page_index, scale, settings, image, duration_ms));
                }
                RenderResponse::SearchResults { query, matches } => {
                    search_results = Some((query, matches));
                }
                RenderResponse::PageLinks { page_index, links } => {
                    self.links_cache.insert(page_index, links);
                }
                RenderResponse::ThumbnailRendered { page_index, image } => {
                    let size = [image.width() as usize, image.height() as usize];
                    let pixels = image.into_raw();
                    let color_image = egui::ColorImage::from_rgba_unmultiplied(size, &pixels);
                    let texture = ctx.load_texture(
                        format!("thumb_{}", page_index),
                        color_image,
                        egui::TextureOptions::LINEAR,
                    );
                    self.thumb_cache.insert(page_index, texture);
                }
                RenderResponse::PrintReady { dir, page_count } => {
                    self.print_preparing = false;
                    if let Some(pdf) = self.print_jobs.remove(&dir) {
                        println!("[PdfReaderApp] {} páginas listas; lanzando diálogo de impresión.", page_count);
                        Self::launch_windows_print(
                            pdf,
                            dir,
                            page_count,
                            self.print_fallback_active.clone(),
                        );
                    }
                }
                RenderResponse::PrintFailed { dir, error } => {
                    self.print_preparing = false;
                    eprintln!("[PdfReaderApp] No se pudieron renderizar las páginas para imprimir: {}", error);
                    let pdf = self.print_jobs.remove(&dir);
                    let _ = std::fs::remove_dir_all(&dir);
                    // Fallback: abrir el documento en el visor externo predeterminado.
                    if let Some(pdf) = pdf {
                        let flag = self.print_fallback_active.clone();
                        std::thread::spawn(move || {
                            let out = std::process::Command::new("powershell")
                                .creation_flags(CREATE_NO_WINDOW)
                                .args([
                                    "-NoProfile",
                                    "-Command",
                                    &format!(
                                        "Start-Process -FilePath '{}'",
                                        pdf.to_string_lossy().replace('\'', "''")
                                    ),
                                ])
                                .output();
                            if matches!(out, Ok(ref o) if o.status.success()) {
                                flag.store(true, std::sync::atomic::Ordering::Relaxed);
                            }
                        });
                    }
                }
                RenderResponse::Error(msg) => {
                    render_error = Some(msg);
                }
            }
        }

        if let Some((query, matches)) = search_results {
            // Ignorar resultados de una consulta ya obsoleta.
            if query == self.search_query.trim() {
                self.search_committed = query;
                self.search_matches = matches;
                self.search_current = 0;
                self.search_pending = false;
                // Saltar a la primera coincidencia, si la hay.
                if let Some(first) = self.search_matches.first() {
                    let page = first.page_index;
                    self.go_to_page(page);
                }
                ctx.request_repaint();
            }
        }

        if let Some((total_pages, page_sizes, outline)) = doc_loaded {
            self.total_pages = total_pages;
            self.page_sizes = page_sizes;
            // Mostrar la pestaña de índice automáticamente si el documento lo trae.
            self.sidebar_tab = if outline.is_empty() {
                SidebarTab::Pages
            } else {
                SidebarTab::Outline
            };
            self.outline = outline;
            // Limpiar cualquier búsqueda del documento anterior.
            self.search_matches.clear();
            self.search_committed.clear();
            self.search_pending = false;
            // Limpiar enlaces del documento anterior.
            self.links_cache.clear();
            self.links_requested.clear();
            // Limpiar miniaturas del documento anterior.
            self.thumb_cache.clear();
            self.thumb_requested.clear();
            // Restaurar la última página vista de este documento, si la hubiera.
            self.current_page = self.saved_page_for_current().unwrap_or(0);
            self.page_input_buffer = (self.current_page + 1).to_string();
            self.scale = 1.0; // Restablecer zoom al 100% por defecto
            self.scale_mode = ScaleMode::Free; // Modo zoom libre por defecto
            self.page_cache.clear();
            self.inflight.clear();
            self.is_rendering = false;
            self.scroll_to_page = Some(self.current_page); // posicionar la vista en la página restaurada
            self.trigger_render();
            ctx.request_repaint();
        }

        // Cargar todas las páginas renderizadas recibidas en este lote a texturas de GPU
        // y almacenarlas en el caché LRU. Cada página es una textura distinta, así que no
        // hay riesgo de destruir/recrear la misma textura que WGPU aún tiene en cola.
        for (page_index, scale, settings, image, duration_ms) in pending_pages {
            // Quitar la petición correspondiente de la lista "en vuelo".
            self.inflight
                .retain(|(p, s, set)| !(*p == page_index && scale_eq(*s, scale) && *set == settings));

            // Convertir RgbaImage a egui::ColorImage
            let size = [image.width() as usize, image.height() as usize];
            let pixels = image.into_raw();
            let color_image = egui::ColorImage::from_rgba_unmultiplied(size, &pixels);

            // Cargar textura en GPU
            let texture = ctx.load_texture(
                format!("pdf_page_{}_{}", page_index, (scale * 100.0) as i32),
                color_image,
                egui::TextureOptions::LINEAR,
            );

            self.insert_into_cache(CachedPage { page_index, scale, settings, texture });

            // El tiempo de render mostrado corresponde a la página actualmente visible.
            if page_index == self.current_page && scale_eq(scale, self.scale) {
                self.render_duration_ms = duration_ms;
                self.is_rendering = false;
            }
            ctx.request_repaint();
        }

        if let Some(msg) = render_error {
            self.error_message = Some(msg);
            self.is_rendering = false;
            // Limpiar las peticiones en vuelo para no quedar bloqueados esperando renders
            // que ya fallaron; los próximos accesos volverán a solicitarlas si hace falta.
            self.inflight.clear();
            ctx.request_repaint();
        }

        // 1b. Debounce del zoom: si la escala cambió hace poco, esperamos a que el usuario
        // se detenga antes de pedir un render nítido. Mientras tanto seguimos repintando.
        if let Some(since) = self.scale_dirty_since {
            if since.elapsed().as_millis() >= RENDER_DEBOUNCE_MS {
                self.scale_dirty_since = None;
                self.trigger_render();
            } else {
                ctx.request_repaint();
            }
        }

        // 2. Manejar eventos de teclado y Drag & Drop
        self.handle_keyboard_shortcuts(ctx);
        self.handle_drag_and_drop(ctx);

        // Paleta del tema activo (se usa en todas las secciones de la UI).
        let pal = self.palette();

        // Densidad de la pantalla. Si cambia (p. ej. mover la ventana a otro monitor),
        // invalidamos el caché para re-renderizar a la nueva nitidez.
        let ppp = ctx.pixels_per_point();
        if (ppp - self.pixels_per_point).abs() > 0.01 {
            self.pixels_per_point = ppp;
            self.page_cache.clear();
            self.inflight.clear();
        }

        // Título de la ventana: «Facil PDF Reader - "documento"». Se envía solo al cambiar.
        let desired_title = match &self.file_path {
            Some(path) => format!(
                "Facil PDF Reader - \"{}\"",
                path.file_stem().unwrap_or_default().to_string_lossy()
            ),
            None => "Facil PDF Reader".to_string(),
        };
        if desired_title != self.last_title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(desired_title.clone()));
            self.last_title = desired_title;
        }

        // 3. BARRA DE HERRAMIENTAS SUPERIOR (Top Panel)
        egui::TopBottomPanel::top("toolbar")
            .frame(egui::Frame::none()
                .fill(pal.bg)
                .inner_margin(egui::Margin::symmetric(14.0, 10.0))
                .stroke(Stroke::new(1.0, pal.surface))
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    // Botón para abrir archivo
                    let open_btn = ui.button(RichText::new("📁 Abrir PDF").strong());
                    if open_btn.clicked() {
                        self.open_file_dialog();
                    }
                    open_btn.on_hover_text("Abrir un PDF (Ctrl + O)");

                    // Botón para imprimir (habilitado si hay un documento activo)
                    let print_btn = ui.add_enabled(
                        self.file_path.is_some(),
                        egui::Button::new(RichText::new("⎙ Imprimir").strong())
                    );
                    if print_btn.clicked() {
                        self.print_document();
                    }
                    print_btn.on_hover_text("Imprimir el documento (Ctrl + P)");

                    ui.separator();

                    // Control de panel lateral
                    if self.total_pages > 0 {
                        let toggle_sidebar_btn = ui.toggle_value(&mut self.show_sidebar, "📖 Sidebar");
                        if toggle_sidebar_btn.clicked() {
                            ctx.request_repaint();
                        }
                        toggle_sidebar_btn.on_hover_text("Mostrar/ocultar la barra lateral");
                        ui.separator();
                    }

                    // Navegación de páginas
                    if self.total_pages > 0 {
                        // Botón anterior
                        let prev_btn = ui.add_enabled(self.current_page > 0, egui::Button::new("◀"));
                        if prev_btn.clicked() {
                            self.go_to_page(self.current_page - 1);
                        }
                        prev_btn.on_hover_text("Página anterior (←)");

                        // Input manual del número de página
                        let page_input = ui.add(
                            egui::TextEdit::singleline(&mut self.page_input_buffer)
                                .desired_width(32.0)
                                .horizontal_align(egui::Align::Center)
                        );
                        page_input.clone().on_hover_text("Ir a la página…");
                        if page_input.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                            if let Ok(num) = self.page_input_buffer.trim().parse::<usize>() {
                                if num > 0 && num <= self.total_pages {
                                    self.go_to_page(num - 1);
                                } else {
                                    self.page_input_buffer = (self.current_page + 1).to_string();
                                }
                            } else {
                                self.page_input_buffer = (self.current_page + 1).to_string();
                            }
                        }

                        ui.label(format!("de {}", self.total_pages));

                        // Botón siguiente
                        let next_btn = ui.add_enabled(self.current_page < self.total_pages - 1, egui::Button::new("▶"));
                        if next_btn.clicked() {
                            self.go_to_page(self.current_page + 1);
                        }
                        next_btn.on_hover_text("Página siguiente (→)");

                        ui.separator();

                        // Zoom manual
                        let zoom_out_btn = ui.button("➖");
                        if zoom_out_btn.clicked() {
                            self.scale_mode = ScaleMode::Free;
                            self.set_display_scale(self.scale / 1.15);
                        }
                        zoom_out_btn.on_hover_text("Alejar (Ctrl + -)");

                        // Porcentaje de zoom editable: arrastra o haz doble clic para teclear un valor.
                        let mut zoom_pct = (self.scale * 100.0).round() as i32;
                        let zoom_drag = ui.add(
                            egui::DragValue::new(&mut zoom_pct)
                                .suffix("%")
                                .range(10..=500)
                                .speed(1.0),
                        );
                        if zoom_drag.changed() {
                            self.scale_mode = ScaleMode::Free;
                            self.set_display_scale(zoom_pct as f32 / 100.0);
                        }
                        zoom_drag.on_hover_text("Nivel de zoom (arrastra o doble clic para escribir)");

                        let zoom_in_btn = ui.button("➕");
                        if zoom_in_btn.clicked() {
                            self.scale_mode = ScaleMode::Free;
                            self.set_display_scale(self.scale * 1.15);
                        }
                        zoom_in_btn.on_hover_text("Acercar (Ctrl + +)");

                        // Botón de tamaño real (100%)
                        let actual_size_btn = ui.button("1:1");
                        if actual_size_btn.clicked() {
                            self.scale_mode = ScaleMode::Free;
                            self.set_display_scale(1.0);
                        }
                        actual_size_btn.on_hover_text("Tamaño real (100%)");

                        ui.separator();

                        // Ajustes predefinidos de Zoom
                        let fit_w_btn = ui.toggle_value(&mut (self.scale_mode == ScaleMode::FitToWidth), "↔ Ajustar Ancho");
                        if fit_w_btn.clicked() {
                            self.scale_mode = ScaleMode::FitToWidth;
                            ctx.request_repaint();
                        }
                        fit_w_btn.on_hover_text("Ajustar al ancho de la ventana");

                        let fit_p_btn = ui.toggle_value(&mut (self.scale_mode == ScaleMode::FitToPage), "↕ Ajustar Alto");
                        if fit_p_btn.clicked() {
                            self.scale_mode = ScaleMode::FitToPage;
                            ctx.request_repaint();
                        }
                        fit_p_btn.on_hover_text("Ajustar la página completa a la ventana");

                        ui.separator();

                        // Rotación
                        let rotate_btn = ui.button("⟲ Rotar");
                        if rotate_btn.clicked() {
                            self.rotation = (self.rotation + 90) % 360;
                            // En esta versión simple rotamos la textura gráficamente
                            ctx.request_repaint();
                        }
                        rotate_btn.on_hover_text("Rotar 90° en sentido horario");

                        ui.separator();

                        // Búsqueda
                        let search_btn = ui.toggle_value(&mut self.show_search, "🔍 Buscar");
                        if search_btn.clicked() && self.show_search {
                            self.search_focus_request = true;
                        }
                        search_btn.on_hover_text("Buscar texto (Ctrl + F)");
                    }

                    // Título/Nombre del archivo a la derecha
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        // Botón de configuración (engranaje)
                        let settings_btn = ui.toggle_value(&mut self.show_settings, RichText::new("⚙").strong().size(18.0));
                        if settings_btn.clicked() {
                            ctx.request_repaint();
                        }
                        settings_btn.on_hover_text("Ajustes de renderizado y calidad");

                        // Conmutador de tema claro/oscuro
                        let theme_icon = if self.dark_mode { "☀" } else { "☁" };
                        let theme_btn = ui.button(RichText::new(theme_icon).size(16.0));
                        if theme_btn.clicked() {
                            self.dark_mode = !self.dark_mode;
                            ctx.set_visuals(build_visuals(self.dark_mode));
                        }
                        theme_btn.on_hover_text("Cambiar entre tema claro y oscuro");
                        // El nombre del documento se muestra en la barra de título de la ventana.
                    });
                });
            });

        // 3b. BARRA DE BÚSQUEDA (debajo de la barra de herramientas)
        if self.show_search && self.total_pages > 0 {
            egui::TopBottomPanel::top("searchbar")
                .frame(egui::Frame::none()
                    .fill(pal.surface)
                    .inner_margin(egui::Margin::symmetric(14.0, 8.0))
                    .stroke(Stroke::new(1.0, pal.surface_hi))
                )
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("🔍").size(16.0));

                        let response = ui.add(
                            egui::TextEdit::singleline(&mut self.search_query)
                                .desired_width(280.0)
                                .hint_text("Buscar en el documento…"),
                        );

                        // Pedir foco al abrir la búsqueda.
                        if self.search_focus_request {
                            response.request_focus();
                            self.search_focus_request = false;
                        }

                        // Enter ejecuta la búsqueda (o salta a la siguiente si ya hay resultados).
                        if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                            if self.search_query.trim() == self.search_committed
                                && !self.search_matches.is_empty()
                            {
                                self.goto_search_match(true);
                            } else {
                                self.run_search();
                            }
                            response.request_focus(); // mantener el foco para seguir navegando
                        }

                        let prev = ui.add_enabled(!self.search_matches.is_empty(), egui::Button::new("⏶"));
                        if prev.clicked() {
                            self.goto_search_match(false);
                        }
                        prev.on_hover_text("Coincidencia anterior");

                        let next = ui.add_enabled(!self.search_matches.is_empty(), egui::Button::new("⏷"));
                        if next.clicked() {
                            self.goto_search_match(true);
                        }
                        next.on_hover_text("Coincidencia siguiente (Enter)");

                        // Estado: "n de m" / "buscando…" / "sin resultados".
                        if self.search_pending {
                            ui.spinner();
                        } else if !self.search_matches.is_empty() {
                            ui.label(
                                RichText::new(format!(
                                    "{} de {}",
                                    self.search_current + 1,
                                    self.search_matches.len()
                                ))
                                .color(pal.accent_text),
                            );
                        } else if !self.search_committed.is_empty() {
                            ui.label(RichText::new("Sin resultados").color(Color32::from_rgb(248, 113, 113)));
                        }

                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.button("🗙").clicked() {
                                self.close_search();
                            }
                        });
                    });

                    // Escape cierra la búsqueda.
                    if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                        self.close_search();
                    }
                });
        }

        // 4. BARRA DE ESTADO INFERIOR (Bottom Panel)
        egui::TopBottomPanel::bottom("statusbar")
            .frame(egui::Frame::none()
                .fill(pal.bg)
                .inner_margin(egui::Margin::symmetric(14.0, 6.0))
                .stroke(Stroke::new(1.0, pal.surface))
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    if self.total_pages > 0 {
                        ui.label(format!("Página activa: {}", self.current_page + 1));
                        ui.separator();
                        if let Some((w, h)) = self.page_sizes.get(self.current_page) {
                            ui.label(format!("Dimensiones: {:.0} x {:.0} pt", w, h));
                        }
                        ui.separator();
                        if self.render_duration_ms > 0 {
                            ui.label(format!("Renderizado: {} ms", self.render_duration_ms));
                        }
                    } else {
                        ui.label("Listo. Suelta un archivo PDF aquí para abrirlo.");
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if self.print_preparing {
                            ui.spinner();
                            ui.label(RichText::new("Preparando impresión…").color(pal.accent_hi));
                        } else if self.is_rendering {
                            ui.spinner();
                            ui.label(RichText::new("Cargando página...").color(pal.accent_hi));
                        } else {
                            ui.label(RichText::new("✔ Motor PDF activo").color(Color32::from_rgb(34, 197, 94)));
                        }
                    });
                });
            });

        // 5. BARRA LATERAL IZQUIERDA (Sidebar)
        if self.total_pages > 0 && self.show_sidebar {
            egui::SidePanel::left("sidebar")
                .resizable(true)
                .default_width(self.sidebar_width)
                .width_range(120.0..=350.0)
                .frame(egui::Frame::none()
                    .fill(pal.bg)
                    .inner_margin(egui::Margin::symmetric(10.0, 10.0))
                    .stroke(Stroke::new(1.0, pal.surface))
                )
                .show(ctx, |ui| {
                    // Selector de pestañas: Páginas / Índice (este último solo si hay marcadores).
                    ui.horizontal(|ui| {
                        if ui
                            .selectable_label(self.sidebar_tab == SidebarTab::Pages, "📄 Páginas")
                            .clicked()
                        {
                            self.sidebar_tab = SidebarTab::Pages;
                        }
                        if !self.outline.is_empty() {
                            if ui
                                .selectable_label(self.sidebar_tab == SidebarTab::Outline, "🔖 Índice")
                                .clicked()
                            {
                                self.sidebar_tab = SidebarTab::Outline;
                            }
                        }
                    });
                    ui.add_space(6.0);
                    ui.separator();
                    ui.add_space(6.0);

                    match self.sidebar_tab {
                        SidebarTab::Pages => self.show_pages_list(ui),
                        SidebarTab::Outline => self.show_outline(ui),
                    }

                    self.sidebar_width = ui.available_width();
                });
        }

        // 5b. PANEL LATERAL DERECHO DE CONFIGURACIÓN (Right Settings Panel)
        if self.show_settings {
            egui::SidePanel::right("settings_panel")
                .resizable(false)
                .default_width(280.0)
                .frame(egui::Frame::none()
                    .fill(pal.bg)
                    .inner_margin(egui::Margin::same(16.0))
                    .stroke(Stroke::new(1.0, pal.surface))
                )
                .show(ctx, |ui| {
                    ui.vertical(|ui| {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("⚙ Ajustes").strong().size(18.0).color(pal.text));
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui.button("🗙").clicked() {
                                    self.show_settings = false;
                                    ctx.request_repaint();
                                }
                            });
                        });
                        
                        ui.add_space(8.0);
                        ui.separator();
                        ui.add_space(12.0);

                        // Controles de calidad
                        ui.label(RichText::new("Resolución y Definición").strong().color(pal.accent_text));
                        ui.add_space(4.0);
                        
                        let mut quality_changed = false;
                        ui.horizontal(|ui| {
                            ui.label("Calidad:");
                            let slider = ui.add(egui::Slider::new(&mut self.settings.quality_multiplier, 1.0..=5.0).step_by(0.1).suffix("x"));
                            if slider.drag_stopped() || (slider.changed() && !slider.dragged()) {
                                quality_changed = true;
                            }
                        });
                        ui.label(RichText::new("Multiplicador interno de escala. Valores más altos (como 4x o 5x) brindan máxima definición en pantallas de alta densidad pero consumen más recursos.").weak().size(10.0));
                        
                        ui.add_space(16.0);
                        ui.separator();
                        ui.add_space(12.0);

                        ui.label(RichText::new("Filtros y Suavizado").strong().color(pal.accent_text));
                        ui.add_space(8.0);

                        let mut settings_changed = false;

                        // Antialiasing de Texto LCD
                        if ui.checkbox(&mut self.settings.use_lcd_text_rendering, "Suavizado LCD (Subpixel)").changed() {
                            settings_changed = true;
                        }
                        ui.label(RichText::new("Habilita suavizado subpixel optimizado para monitores LCD, aumentando drásticamente la claridad de fuentes pequeñas.").weak().size(10.0));
                        ui.add_space(10.0);

                        // Calidad de Impresión
                        if ui.checkbox(&mut self.settings.use_print_quality, "Modo Imprenta").changed() {
                            settings_changed = true;
                        }
                        ui.label(RichText::new("Fuerza a PDFium a renderizar el documento con los parámetros de máxima fidelidad tipográfica de impresión.").weak().size(10.0));
                        ui.add_space(10.0);

                        // Grayscale mode
                        if ui.checkbox(&mut self.settings.grayscale_mode, "Escala de Grises").changed() {
                            settings_changed = true;
                        }
                        ui.label(RichText::new("Convierte la visualización del PDF en blanco y negro, ideal para lectura descansada.").weak().size(10.0));
                        ui.add_space(10.0);

                        // Modo nocturno (invertir colores)
                        if ui.checkbox(&mut self.settings.invert_mode, "Modo Nocturno (invertir)").changed() {
                            settings_changed = true;
                        }
                        ui.label(RichText::new("Invierte los colores del documento (fondo oscuro, texto claro) para una lectura más cómoda de noche.").weak().size(10.0));
                        ui.add_space(10.0);

                        // Renderizar Anotaciones
                        if ui.checkbox(&mut self.settings.render_annotations, "Mostrar Anotaciones").changed() {
                            settings_changed = true;
                        }
                        ui.add_space(10.0);

                        // Renderizar Formularios
                        if ui.checkbox(&mut self.settings.render_form_data, "Mostrar Datos de Formulario").changed() {
                            settings_changed = true;
                        }

                        // Si algo cambió, invalidar el caché (las texturas previas usan otros ajustes)
                        // y volver a renderizar.
                        if quality_changed || settings_changed {
                            self.page_cache.clear();
                            self.inflight.clear();
                            self.trigger_render();
                        }
                    });
                });
        }

        // 6. PANEL CENTRAL DE VISUALIZACIÓN (Central Panel)
        egui::CentralPanel::default()
            .frame(egui::Frame::none().fill(pal.viewport)) // Fondo de contraste tras las hojas
            .show(ctx, |ui| {
                // Banner de error si existe
                if let Some(err) = self.error_message.clone() {
                    ui.allocate_ui(Vec2::new(ui.available_width(), 40.0), |ui| {
                        egui::Frame::none()
                            .fill(Color32::from_rgb(153, 27, 27)) // Rojo oscuro
                            .inner_margin(8.0)
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new(format!("⚠ Error: {}", err)).color(Color32::WHITE).strong());
                                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                        if ui.button("🗙 Cerrar").clicked() {
                                            self.error_message = None;
                                        }
                                    });
                                });
                            });
                    });
                }

                // Banner de fallback de impresión si está activo
                if self.print_fallback_active.load(std::sync::atomic::Ordering::Relaxed) {
                    ui.allocate_ui(Vec2::new(ui.available_width(), 65.0), |ui| {
                        egui::Frame::none()
                            .fill(Color32::from_rgb(30, 41, 59)) // slate-800
                            .stroke(Stroke::new(1.0, Color32::from_rgb(99, 102, 241))) // Borde sutil índigo
                            .inner_margin(egui::Margin::symmetric(16.0, 10.0))
                            .rounding(6.0)
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new("ℹ").size(20.0).color(Color32::from_rgb(129, 140, 248))); // indigo-400
                                    ui.vertical(|ui| {
                                        ui.label(RichText::new("No se pudo iniciar la impresión directa (tu sistema no tiene una aplicación asociada para imprimir PDFs).").strong().color(Color32::WHITE));
                                        ui.label(RichText::new("Hemos abierto el documento en tu visor externo predeterminado. Puedes imprimirlo desde allí usando Ctrl + P.").size(11.0).color(Color32::from_rgb(148, 163, 184)));
                                    });
                                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                        if ui.button("Entendido").clicked() {
                                            self.print_fallback_active.store(false, std::sync::atomic::Ordering::Relaxed);
                                        }
                                    });
                                });
                            });
                    });
                    ui.add_space(8.0);
                }

                // Si no hay ningún PDF cargado, mostramos la pantalla de inicio elegante
                if self.total_pages == 0 {
                    ui.centered_and_justified(|ui| {
                        ui.vertical_centered(|ui| {
                            ui.add_space(100.0);
                            ui.label(RichText::new("📚 Facil PDF Reader").heading().size(36.0).strong().color(pal.text));
                            ui.add_space(8.0);
                            ui.label(RichText::new("Un visor nativo ultra rápido, simple y extensible.").size(16.0).color(pal.text_weak));
                            ui.add_space(32.0);

                            // Caja de arrastre elegante
                            let _drag_area = egui::Frame::none()
                                .fill(pal.surface)
                                .stroke(Stroke::new(2.0, pal.accent)) // Borde indigo
                                .inner_margin(40.0)
                                .rounding(8.0)
                                .show(ui, |ui| {
                                    ui.vertical_centered(|ui| {
                                        let btn = ui.add(egui::Button::new(RichText::new("Seleccionar un Archivo PDF").size(18.0).strong())
                                            .fill(Color32::from_rgb(79, 70, 229))
                                            .min_size(Vec2::new(240.0, 48.0))
                                        );
                                        if btn.clicked() {
                                            self.open_file_dialog();
                                        }
                                        ui.add_space(16.0);
                                        ui.label(RichText::new("o arrastra y suelta tu archivo PDF aquí").color(Color32::from_rgb(100, 116, 139)));
                                    });
                                });

                            // Lista de archivos recientes (clic para reabrir).
                            if !self.recent_files.is_empty() {
                                ui.add_space(36.0);
                                ui.label(RichText::new("Recientes").strong().color(Color32::from_rgb(148, 163, 184)));
                                ui.add_space(8.0);
                                let recents = self.recent_files.clone();
                                let mut to_open: Option<PathBuf> = None;
                                for path in recents.iter().take(6) {
                                    let name = path
                                        .file_name()
                                        .unwrap_or_default()
                                        .to_string_lossy()
                                        .to_string();
                                    let btn = ui.add(
                                        egui::Button::new(
                                            RichText::new(format!("📄  {}", name))
                                                .color(pal.text_soft),
                                        )
                                        .frame(false),
                                    );
                                    if btn.clicked() {
                                        to_open = Some(path.clone());
                                    }
                                    btn.on_hover_text(path.to_string_lossy().to_string());
                                }
                                if let Some(path) = to_open {
                                    self.load_pdf(path);
                                }
                            }

                            ui.add_space(48.0);
                            ui.label(RichText::new("Atajos Rápidos:").strong().color(Color32::from_rgb(148, 163, 184)));
                            ui.label(RichText::new("Ctrl + O : Abrir PDF    •    Flechas izq/der : Navegar páginas    •    Ctrl + +/- : Zoom").color(Color32::from_rgb(100, 116, 139)));
                        });
                    });
                    return;
                }

                // ---- Escala para los modos "Ajustar" (basada en la página actual) ----
                let avail = ui.available_size();
                let cur_dim = self.page_dim(self.current_page);
                let calculated_scale = match self.scale_mode {
                    ScaleMode::FitToWidth => ((avail.x - 32.0).at_least(100.0) / cur_dim.x).at_most(3.0),
                    ScaleMode::FitToPage => {
                        let sw = (avail.x - 32.0).at_least(100.0) / cur_dim.x;
                        let sh = (avail.y - 32.0).at_least(100.0) / cur_dim.y;
                        sw.min(sh).at_most(3.0)
                    }
                    ScaleMode::Free => self.scale,
                };
                if self.scale_mode != ScaleMode::Free {
                    self.set_display_scale(calculated_scale);
                }

                // ---- Zoom centrado en el cursor (Ctrl + rueda) ----
                let (ctrl_down, raw_scroll, pointer) = ctx.input(|i| {
                    (i.modifiers.command, i.raw_scroll_delta.y, i.pointer.latest_pos())
                });
                if ctrl_down && raw_scroll != 0.0 {
                    let old_scale = self.scale;
                    let factor = if raw_scroll > 0.0 { 1.1 } else { 1.0 / 1.1 };
                    self.scale_mode = ScaleMode::Free;
                    self.set_display_scale(old_scale * factor);
                    let real_factor = self.scale / old_scale; // factor efectivo tras el clamp
                    if let Some(ptr) = pointer {
                        if self.last_viewport.contains(ptr) {
                            // Mantener fijo el punto del contenido bajo el cursor al escalar.
                            let rel_y = ptr.y - self.last_viewport.top();
                            let content_y = self.last_offset.y + rel_y;
                            self.pending_scroll_offset = Some((content_y * real_factor - rel_y).max(0.0));
                        }
                    }
                }

                // ---- Geometría de las páginas apiladas verticalmente ----
                const GAP: f32 = 16.0;
                const MARGIN: f32 = 24.0;
                let scale = self.scale;
                let mut tops = Vec::with_capacity(self.total_pages);
                let mut y = MARGIN;
                let mut max_w = 0.0_f32;
                for i in 0..self.total_pages {
                    let d = self.page_dim(i) * scale;
                    tops.push(y);
                    y += d.y + GAP;
                    max_w = max_w.max(d.x);
                }
                let total_h = (y - GAP + MARGIN).max(MARGIN);

                // ---- Área de scroll continuo ----
                let mut area = egui::ScrollArea::both().auto_shrink([false; 2]);
                if let Some(off) = self.pending_scroll_offset.take() {
                    area = area.vertical_scroll_offset(off);
                } else if let Some(p) = self.scroll_to_page.take() {
                    let off = (tops.get(p).copied().unwrap_or(0.0) - MARGIN).max(0.0);
                    area = area.vertical_scroll_offset(off);
                }

                let out = area.show_viewport(ui, |ui, viewport| {
                    // Reservar el área total para que la barra de scroll refleje todo el documento.
                    let content_w = max_w.max(viewport.width());
                    let (content_rect, _) =
                        ui.allocate_exact_size(Vec2::new(content_w, total_h), egui::Sense::hover());
                    let origin = content_rect.min;
                    let clip = ui.clip_rect();
                    let prefetch = viewport.height(); // margen de prerenderizado (una pantalla)

                    for i in 0..self.total_pages {
                        let d = self.page_dim(i) * scale;
                        let x = origin.x + (content_w - d.x) * 0.5;
                        let top = origin.y + tops[i];
                        let page_rect = egui::Rect::from_min_size(egui::pos2(x, top), d);

                        // Solicitar el render de las páginas cercanas a la vista, pero no mientras
                        // el zoom está en curso (debounce): así no inundamos el hilo de render.
                        if self.scale_dirty_since.is_none()
                            && page_rect.bottom() >= clip.top() - prefetch
                            && page_rect.top() <= clip.bottom() + prefetch
                        {
                            self.request_page(i);
                        }

                        // Dibujar solo las realmente visibles.
                        if clip.intersects(page_rect) {
                            self.draw_page(ui, page_rect, i);
                        }
                    }

                    // Determinar la página "actual": la que ocupa el centro del viewport.
                    let center = viewport.center().y;
                    let mut cur = self.current_page;
                    for i in 0..self.total_pages {
                        let h = self.page_dim(i).y * scale;
                        if center >= tops[i] && center < tops[i] + h + GAP {
                            cur = i;
                            break;
                        }
                    }
                    if cur != self.current_page {
                        self.current_page = cur;
                        self.page_input_buffer = (cur + 1).to_string();
                        self.remember_current_page();
                        if !self.links_cache.contains_key(&cur) && self.links_requested.insert(cur) {
                            let _ = self.tx_cmd.send(RenderCommand::GetLinks { page_index: cur });
                        }
                    }
                });

                // Guardar el estado del scroll para anclar el zoom al cursor en el próximo frame.
                self.last_offset = out.state.offset;
                self.last_viewport = out.inner_rect;
            });
    }
}

/// Abre una URL (o ruta) externa en la aplicación predeterminada del sistema (Windows).
fn open_external(uri: &str) {
    // Validación mínima: evitar lanzar cosas que no parezcan un enlace web/archivo.
    let is_safe = uri.starts_with("http://")
        || uri.starts_with("https://")
        || uri.starts_with("mailto:");
    if !is_safe {
        eprintln!("[PdfReaderApp] Enlace externo ignorado por seguridad: {:?}", uri);
        return;
    }
    let uri = uri.to_string();
    std::thread::spawn(move || {
        let _ = std::process::Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                &format!("Start-Process '{}'", uri.replace('\'', "''")),
            ])
            .output();
    });
}

// ---------------------------------------------------------------------------
// Persistencia ligera del estado (sin dependencias extra: formato de texto plano).
// ---------------------------------------------------------------------------

/// Carga los recientes y el mapa de últimas páginas desde el almacenamiento de eframe.
fn load_persisted_state(
    storage: Option<&dyn eframe::Storage>,
) -> (Vec<PathBuf>, HashMap<String, usize>) {
    let Some(storage) = storage else {
        return (Vec::new(), HashMap::new());
    };

    let recent = storage
        .get_string(STORAGE_KEY_RECENT)
        .map(|s| deserialize_recent(&s))
        .unwrap_or_default();

    let last_pages = storage
        .get_string(STORAGE_KEY_LAST_PAGES)
        .map(|s| deserialize_last_pages(&s))
        .unwrap_or_default();

    (recent, last_pages)
}

/// Serializa los recientes: una ruta por línea.
fn serialize_recent(recent: &[PathBuf]) -> String {
    recent
        .iter()
        .map(|p| p.to_string_lossy().to_string())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Reconstruye los recientes, conservando solo los archivos que aún existen.
fn deserialize_recent(data: &str) -> Vec<PathBuf> {
    data.lines()
        .filter(|l| !l.trim().is_empty())
        .map(PathBuf::from)
        .filter(|p| p.exists())
        .take(MAX_RECENT_FILES)
        .collect()
}

/// Serializa el mapa de últimas páginas: "ruta\tpágina" por línea.
fn serialize_last_pages(map: &HashMap<String, usize>) -> String {
    map.iter()
        .map(|(path, page)| format!("{}\t{}", path, page))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Reconstruye el mapa de últimas páginas, descartando entradas inválidas o inexistentes.
fn deserialize_last_pages(data: &str) -> HashMap<String, usize> {
    data.lines()
        .filter_map(|line| {
            let (path, page) = line.split_once('\t')?;
            let page: usize = page.trim().parse().ok()?;
            if Path::new(path).exists() {
                Some((path.to_string(), page))
            } else {
                None
            }
        })
        .collect()
}
