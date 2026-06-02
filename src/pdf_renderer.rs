use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::Instant;
use image::RgbaImage;
use pdfium_render::prelude::*;

/// Parámetros detallados de renderizado del documento PDF.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RenderSettings {
    /// Multiplicador de escala interna para Super-DPI (calidad de renderizado).
    pub quality_multiplier: f32,
    /// Activar/Desactivar suavizado de fuentes subpixel para LCD (ClearType).
    pub use_lcd_text_rendering: bool,
    /// Utilizar calidad de impresión nativa (fidelidad de tipografías y formas).
    pub use_print_quality: bool,
    /// Forzar renderizado en escala de grises.
    pub grayscale_mode: bool,
    /// Invertir colores (modo nocturno): fondo oscuro y texto claro.
    pub invert_mode: bool,
    /// Renderizar anotaciones en el PDF.
    pub render_annotations: bool,
    /// Renderizar campos de formulario y datos.
    pub render_form_data: bool,
}

impl Default for RenderSettings {
    fn default() -> Self {
        Self {
            quality_multiplier: 1.5,
            use_lcd_text_rendering: true,
            use_print_quality: true,
            grayscale_mode: false,
            invert_mode: false,
            render_annotations: true,
            render_form_data: true,
        }
    }
}

/// Una entrada del índice (marcador / bookmark) del documento, ya aplanada con su nivel
/// de anidamiento para renderizarla cómodamente en la barra lateral.
#[derive(Clone, Debug)]
pub struct OutlineItem {
    pub title: String,
    /// Página de destino (0-based). `None` si el marcador no apunta a una página concreta.
    pub page_index: Option<usize>,
    /// Nivel de anidamiento (0 = nivel superior) para la sangría.
    pub level: usize,
}

/// Destino de un enlace dentro del PDF.
#[derive(Clone, Debug)]
pub enum LinkTarget {
    /// Salto a una página del mismo documento (0-based).
    Page(usize),
    /// Enlace externo (URL).
    Uri(String),
}

/// Un enlace de una página: rectángulo (en puntos PDF, origen abajo-izquierda) y destino.
#[derive(Clone, Debug)]
pub struct LinkItem {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
    pub target: LinkTarget,
}

/// Una coincidencia de búsqueda: página y rectángulo (en puntos PDF, origen abajo-izquierda).
#[derive(Clone, Copy, Debug)]
pub struct SearchMatch {
    pub page_index: usize,
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

/// Comandos enviados desde la interfaz gráfica al hilo de renderizado en segundo plano.
pub enum RenderCommand {
    /// Cargar un nuevo documento PDF desde la ruta especificada.
    LoadDocument { path: PathBuf },
    /// Renderizar una página específica con un factor de escala (zoom) y opciones.
    /// `dpi` es el `pixels_per_point` de la pantalla, para renderizar a la densidad física real.
    RenderPage {
        page_index: usize,
        scale: f32,
        settings: RenderSettings,
        dpi: f32,
    },
    /// Buscar texto en todo el documento.
    Search { query: String, match_case: bool },
    /// Obtener los enlaces de una página concreta.
    GetLinks { page_index: usize },
    /// Renderizar una miniatura (baja resolución) de una página para la barra lateral.
    RenderThumbnail { page_index: usize },
    /// Renderizar todas las páginas a PNG en `dir` (alta resolución) para imprimir.
    RenderForPrint { dir: PathBuf },
}

/// Eventos de respuesta enviados desde el hilo de renderizado de vuelta a la GUI.
pub enum RenderResponse {
    /// Documento cargado exitosamente. Retorna la cantidad de páginas y el tamaño nativo de cada una (ancho, alto) en puntos.
    DocumentLoaded {
        total_pages: usize,
        page_sizes: Vec<(f32, f32)>,
        outline: Vec<OutlineItem>,
    },
    /// Renderizado completado para una página específica.
    /// Se incluyen `scale` y `settings` para que la GUI pueda cachear la textura
    /// con la clave exacta de los parámetros con los que fue generada.
    PageRendered {
        page_index: usize,
        scale: f32,
        settings: RenderSettings,
        image: RgbaImage,
        duration_ms: u128,
    },
    /// Resultados de una búsqueda de texto en el documento.
    SearchResults { query: String, matches: Vec<SearchMatch> },
    /// Enlaces de una página.
    PageLinks { page_index: usize, links: Vec<LinkItem> },
    /// Miniatura de una página renderizada.
    ThumbnailRendered { page_index: usize, image: RgbaImage },
    /// Las páginas de impresión se renderizaron correctamente en `dir`.
    PrintReady { dir: PathBuf, page_count: usize },
    /// Falló el renderizado de las páginas de impresión.
    PrintFailed { dir: PathBuf, error: String },
    /// Ha ocurrido un error durante la carga o el renderizado.
    Error(String),
}

/// Recorre el árbol de marcadores (bookmarks) en profundidad, aplanándolo a una lista con
/// niveles. Los hermanos se recorren en bucle (evita recursión profunda en índices largos).
fn walk_bookmarks(start: Option<PdfBookmark<'_>>, level: usize, out: &mut Vec<OutlineItem>) {
    let mut node = start;
    while let Some(bookmark) = node {
        if let Some(title) = bookmark.title() {
            let page_index = bookmark
                .destination()
                .and_then(|d| d.page_index().ok())
                .map(|p| p as usize);
            out.push(OutlineItem { title, page_index, level });
        }
        walk_bookmarks(bookmark.first_child(), level + 1, out);
        node = bookmark.next_sibling();
    }
}

/// Busca `query` en todo el documento y devuelve los rectángulos de cada coincidencia.
fn search_document(doc: &PdfDocument<'_>, query: &str, match_case: bool) -> Vec<SearchMatch> {
    const MAX_MATCHES: usize = 5000; // tope de seguridad para documentos enormes
    let mut out = Vec::new();
    let options = PdfSearchOptions::new().match_case(match_case);
    let pages = doc.pages();

    for i in 0..pages.len() {
        let Ok(page) = pages.get(i) else { continue };
        let Ok(text) = page.text() else { continue };
        let Ok(search) = text.search(query, &options) else { continue };

        for segments in search.iter(PdfSearchDirection::SearchForward) {
            let (mut l, mut b, mut r, mut t) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
            let mut any = false;
            for seg in segments.iter() {
                let bounds = seg.bounds();
                l = l.min(bounds.left().value);
                r = r.max(bounds.right().value);
                b = b.min(bounds.bottom().value);
                t = t.max(bounds.top().value);
                any = true;
            }
            if any {
                out.push(SearchMatch {
                    page_index: i as usize,
                    left: l,
                    top: t,
                    right: r,
                    bottom: b,
                });
            }
        }
        if out.len() >= MAX_MATCHES {
            break;
        }
    }
    out
}

/// Extrae los enlaces de una página: rectángulo (en puntos) y destino (página o URL).
fn get_page_links(doc: &PdfDocument<'_>, page_index: usize) -> Vec<LinkItem> {
    let mut out = Vec::new();
    let pages = doc.pages();
    let Ok(page) = pages.get(page_index as u16) else {
        return out;
    };

    for link in page.links().iter() {
        let Ok(rect) = link.rect() else { continue };

        // Resolver destino: primero un destino directo, luego la acción (URL o GoTo local).
        let target = if let Some(dest) = link.destination() {
            dest.page_index().ok().map(|p| LinkTarget::Page(p as usize))
        } else {
            match link.action() {
                Some(PdfAction::Uri(uri)) => uri.uri().ok().map(LinkTarget::Uri),
                Some(PdfAction::LocalDestination(local)) => local
                    .destination()
                    .ok()
                    .and_then(|d| d.page_index().ok())
                    .map(|p| LinkTarget::Page(p as usize)),
                _ => None,
            }
        };

        if let Some(target) = target {
            out.push(LinkItem {
                left: rect.left().value,
                top: rect.top().value,
                right: rect.right().value,
                bottom: rect.bottom().value,
                target,
            });
        }
    }
    out
}

/// Renderiza todas las páginas del documento a archivos PNG de alta resolución en `dir`,
/// para que el script de impresión las envíe a la impresora. Se ejecuta en este hilo (la única
/// instancia de PDFium del proceso), evitando crear una segunda instancia que rompería la librería.
fn render_all_for_print(doc: &PdfDocument<'_>, dir: &Path) -> Result<usize, String> {
    const PRINT_SCALE: f32 = 3.0; // ~216 DPI: buena calidad de impresión sin un consumo excesivo
    let pages = doc.pages();
    let count = pages.len() as usize;
    if count == 0 {
        return Err("El documento no tiene páginas.".to_string());
    }

    for i in 0..count {
        let page = pages
            .get(i as u16)
            .map_err(|e| format!("No se pudo obtener la página {}: {:?}", i + 1, e))?;
        let w = page.width().value;
        let h = page.height().value;
        let target_w = ((w * PRINT_SCALE) as i32).max(1);
        let target_h = ((h * PRINT_SCALE) as i32).max(1);

        let config = PdfRenderConfig::new()
            .set_target_width(target_w)
            .set_target_height(target_h)
            .use_print_quality(true)
            .render_annotations(true)
            .render_form_data(true);

        let bitmap = page
            .render_with_config(&config)
            .map_err(|e| format!("Error al renderizar la página {}: {:?}", i + 1, e))?;
        bitmap
            .as_image()
            .into_rgba8()
            .save(dir.join(format!("page_{}.png", i)))
            .map_err(|e| format!("Error al guardar la página {}: {:?}", i + 1, e))?;
    }
    Ok(count)
}

/// Renderiza una miniatura de baja resolución de una página (lado mayor ≈ 200px), rápida y
/// sin filtros costosos, para la lista de páginas de la barra lateral.
fn render_thumbnail(doc: &PdfDocument<'_>, page_index: usize) -> Option<RgbaImage> {
    const THUMB_MAX: f32 = 200.0;
    let pages = doc.pages();
    let page = pages.get(page_index as u16).ok()?;
    let w = page.width().value;
    let h = page.height().value;
    let scale = (THUMB_MAX / w.max(h).max(1.0)).min(1.0);
    let target_w = ((w * scale) as i32).max(1);
    let target_h = ((h * scale) as i32).max(1);

    let config = PdfRenderConfig::new()
        .set_target_width(target_w)
        .set_target_height(target_h);
    let bitmap = page.render_with_config(&config).ok()?;
    Some(bitmap.as_image().into_rgba8())
}

/// Renderiza una única página a un `RgbaImage` aplicando los parámetros indicados.
/// Devuelve el `RenderResponse` ya listo para enviar a la GUI.
fn render_one(
    doc: &PdfDocument<'_>,
    page_index: usize,
    scale: f32,
    settings: RenderSettings,
    dpi: f32,
) -> RenderResponse {
    let start_time = Instant::now();
    let pages = doc.pages();

    if page_index >= pages.len() as usize {
        return RenderResponse::Error(format!(
            "Índice de página fuera de límites ({} >= {})",
            page_index,
            pages.len()
        ));
    }

    let page = match pages.get(page_index as u16) {
        Ok(p) => p,
        Err(e) => {
            return RenderResponse::Error(format!(
                "No se pudo cargar la página del documento: {:?}",
                e
            ));
        }
    };

    // Obtener dimensiones de la página
    let w_points = page.width().value;
    let h_points = page.height().value;

    // Escalar las dimensiones nativas para el renderizado. Se incluye `dpi` (pixels_per_point de
    // la pantalla) para que la textura tenga la densidad de píxeles físicos real: así el texto sale
    // nítido en monitores con escalado de Windows o de alta resolución, sin depender solo de la calidad.
    let render_scale = scale * settings.quality_multiplier * dpi.max(1.0);
    let mut target_width = (w_points * render_scale) as u32;
    let mut target_height = (h_points * render_scale) as u32;

    // Limitar proporcionalmente al tamaño máximo de textura de GPU soportado por wgpu (8192px)
    // para evitar pánicos por desbordamiento de límites de hardware
    const MAX_TEXTURE_SIZE: u32 = 8192;
    if target_width > MAX_TEXTURE_SIZE || target_height > MAX_TEXTURE_SIZE {
        let w_ratio = MAX_TEXTURE_SIZE as f32 / target_width as f32;
        let h_ratio = MAX_TEXTURE_SIZE as f32 / target_height as f32;
        let ratio = w_ratio.min(h_ratio);
        target_width = (target_width as f32 * ratio) as u32;
        target_height = (target_height as f32 * ratio) as u32;
    }

    let render_config = PdfRenderConfig::new()
        .set_target_width(target_width as i32)
        .set_target_height(target_height as i32)
        .use_lcd_text_rendering(settings.use_lcd_text_rendering)
        .use_print_quality(settings.use_print_quality)
        .render_annotations(settings.render_annotations)
        .render_form_data(settings.render_form_data);

    match page.render_with_config(&render_config) {
        Ok(bitmap) => {
            let dyn_image = bitmap.as_image();
            // Convertir a RgbaImage (formato requerido por egui)
            let mut rgba_image = dyn_image.into_rgba8();

            // Aplicar conversión a escala de grises mediante la biblioteca image si está activo
            if settings.grayscale_mode {
                let dynamic = image::DynamicImage::ImageRgba8(rgba_image);
                rgba_image = dynamic.grayscale().to_rgba8();
            }

            // Modo nocturno: invertir los canales de color (se preserva el alfa).
            if settings.invert_mode {
                for pixel in rgba_image.pixels_mut() {
                    pixel[0] = 255 - pixel[0];
                    pixel[1] = 255 - pixel[1];
                    pixel[2] = 255 - pixel[2];
                }
            }

            RenderResponse::PageRendered {
                page_index,
                scale,
                settings,
                image: rgba_image,
                duration_ms: start_time.elapsed().as_millis(),
            }
        }
        Err(e) => RenderResponse::Error(format!("Error de renderizado de PDFium: {:?}", e)),
    }
}

/// Inicia el hilo en segundo plano de renderizado de PDFium.
///
/// `ctx` es el contexto de egui; se usa para solicitar un repintado de la GUI en cuanto
/// hay una respuesta disponible, de modo que las páginas renderizadas (incluidas las de
/// prefetch) aparezcan sin depender de que el usuario mueva el ratón.
///
/// Retorna un canal emisor para enviarle comandos y un canal receptor para recibir las imágenes renderizadas.
pub fn start_renderer_thread(ctx: egui::Context) -> (Sender<RenderCommand>, Receiver<RenderResponse>) {
    let (tx_cmd, rx_cmd) = mpsc::channel::<RenderCommand>();
    let (tx_res, rx_res) = mpsc::channel::<RenderResponse>();

    thread::spawn(move || {
        println!("[PdfRenderer] Hilo de renderizado iniciado.");

        // 1. Inicializar la biblioteca PDFium en el hilo de segundo plano.
        // PDFium no es completamente thread-safe a nivel interno, por lo que realizar todas las llamadas
        // desde este hilo único dedicado garantiza estabilidad del 100%.
        let dll_path = crate::installer::pdfium_dll_path();
        let pdfium = Pdfium::new(
            Pdfium::bind_to_library(&dll_path)
                .or_else(|_| Pdfium::bind_to_library("pdfium.dll"))
                .or_else(|_| Pdfium::bind_to_system_library())
                .expect("No se pudo enlazar con pdfium.dll"),
        );

        // Documento cargado en memoria durante la vida del hilo.
        let mut loaded_document: Option<PdfDocument<'_>> = None;

        // 2. Loop de eventos/comandos del canal con *coalescing*.
        // En lugar de procesar comando por comando, drenamos todos los pendientes en un lote
        // y descartamos los renders obsoletos (mismo índice de página → nos quedamos con el último).
        // Esto evita el lag al arrastrar el slider de calidad o pulsar zoom repetidamente,
        // a la vez que preserva los renders de páginas distintas (prefetch).
        loop {
            // Bloquear hasta recibir al menos un comando; si el canal se cierra, terminar.
            let first = match rx_cmd.recv() {
                Ok(cmd) => cmd,
                Err(_) => break,
            };
            let mut batch = vec![first];
            while let Ok(cmd) = rx_cmd.try_recv() {
                batch.push(cmd);
            }

            // Si hay alguna carga de documento en el lote, solo importa la última;
            // todo lo anterior queda invalidado.
            let last_load = batch
                .iter()
                .rposition(|c| matches!(c, RenderCommand::LoadDocument { .. }));

            let render_start = if let Some(load_idx) = last_load {
                if let RenderCommand::LoadDocument { path } = &batch[load_idx] {
                    println!("[PdfRenderer] Cargando documento: {:?}", path);
                    // Liberar cualquier documento anterior para liberar memoria
                    loaded_document = None;

                    match pdfium.load_pdf_from_file(path, None) {
                        Ok(doc) => {
                            let pages = doc.pages();
                            let total_pages = pages.len() as usize;
                            let mut page_sizes = Vec::with_capacity(total_pages);

                            for page_index in 0..pages.len() {
                                if let Ok(page) = pages.get(page_index) {
                                    page_sizes.push((page.width().value, page.height().value));
                                } else {
                                    page_sizes.push((612.0, 792.0)); // Carta por defecto en caso de error
                                }
                            }

                            // Extraer el índice (marcadores) del documento, aplanado con niveles.
                            let mut outline = Vec::new();
                            walk_bookmarks(doc.bookmarks().root(), 0, &mut outline);

                            loaded_document = Some(doc);
                            let _ = tx_res.send(RenderResponse::DocumentLoaded {
                                total_pages,
                                page_sizes,
                                outline,
                            });
                        }
                        Err(e) => {
                            let _ = tx_res
                                .send(RenderResponse::Error(format!("Error al abrir el PDF: {:?}", e)));
                        }
                    }
                    ctx.request_repaint();
                }
                load_idx + 1
            } else {
                0
            };

            // Deduplicar los RenderPage posteriores a la última carga, conservando los
            // parámetros más recientes por página (orden de primera aparición).
            let mut renders: Vec<(usize, f32, RenderSettings, f32)> = Vec::new();
            for cmd in &batch[render_start..] {
                if let RenderCommand::RenderPage { page_index, scale, settings, dpi } = cmd {
                    if let Some(existing) = renders.iter_mut().find(|(p, _, _, _)| p == page_index) {
                        existing.1 = *scale;
                        existing.2 = *settings;
                        existing.3 = *dpi;
                    } else {
                        renders.push((*page_index, *scale, *settings, *dpi));
                    }
                }
            }

            for (page_index, scale, settings, dpi) in renders {
                if let Some(ref doc) = loaded_document {
                    let response = render_one(doc, page_index, scale, settings, dpi);
                    let _ = tx_res.send(response);
                } else {
                    let _ = tx_res.send(RenderResponse::Error(
                        "No se puede renderizar: No hay ningún documento cargado.".to_string(),
                    ));
                }
                ctx.request_repaint();
            }

            // Procesar la última búsqueda solicitada en el lote (las anteriores quedan obsoletas).
            if let Some(RenderCommand::Search { query, match_case }) = batch[render_start..]
                .iter()
                .rev()
                .find(|c| matches!(c, RenderCommand::Search { .. }))
            {
                if let Some(ref doc) = loaded_document {
                    let matches = search_document(doc, query, *match_case);
                    let _ = tx_res.send(RenderResponse::SearchResults {
                        query: query.clone(),
                        matches,
                    });
                }
                ctx.request_repaint();
            }

            // Resolver peticiones de enlaces (deduplicadas por página).
            let mut link_pages: Vec<usize> = Vec::new();
            for cmd in &batch[render_start..] {
                if let RenderCommand::GetLinks { page_index } = cmd {
                    if !link_pages.contains(page_index) {
                        link_pages.push(*page_index);
                    }
                }
            }
            for page_index in link_pages {
                if let Some(ref doc) = loaded_document {
                    let links = get_page_links(doc, page_index);
                    let _ = tx_res.send(RenderResponse::PageLinks { page_index, links });
                    ctx.request_repaint();
                }
            }

            // Renderizar miniaturas solicitadas (deduplicadas por página).
            let mut thumb_pages: Vec<usize> = Vec::new();
            for cmd in &batch[render_start..] {
                if let RenderCommand::RenderThumbnail { page_index } = cmd {
                    if !thumb_pages.contains(page_index) {
                        thumb_pages.push(*page_index);
                    }
                }
            }
            for page_index in thumb_pages {
                if let Some(ref doc) = loaded_document {
                    if let Some(image) = render_thumbnail(doc, page_index) {
                        let _ = tx_res.send(RenderResponse::ThumbnailRendered { page_index, image });
                        ctx.request_repaint();
                    }
                }
            }

            // Renderizar las páginas para impresión (en este mismo hilo de PDFium).
            for cmd in &batch[render_start..] {
                if let RenderCommand::RenderForPrint { dir } = cmd {
                    let response = if let Some(ref doc) = loaded_document {
                        match render_all_for_print(doc, dir) {
                            Ok(page_count) => RenderResponse::PrintReady {
                                dir: dir.clone(),
                                page_count,
                            },
                            Err(error) => RenderResponse::PrintFailed {
                                dir: dir.clone(),
                                error,
                            },
                        }
                    } else {
                        RenderResponse::PrintFailed {
                            dir: dir.clone(),
                            error: "No hay ningún documento cargado.".to_string(),
                        }
                    };
                    let _ = tx_res.send(response);
                    ctx.request_repaint();
                }
            }
        }

        println!("[PdfRenderer] Hilo de renderizado finalizado.");
    });

    (tx_cmd, rx_res)
}
