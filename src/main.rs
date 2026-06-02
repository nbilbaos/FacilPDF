mod app;
mod installer;
mod pdf_renderer;

fn main() -> eframe::Result<()> {
    // 1. Asegurar la presencia de pdfium.dll localmente (descarga automática si no existe)
    installer::ensure_pdfium_installed();

    // 2. Archivo PDF pasado como argumento (p. ej. al abrir por doble clic vía asociación de archivo).
    let initial_file = std::env::args()
        .nth(1)
        .map(std::path::PathBuf::from)
        .filter(|p| p.extension().map_or(false, |e| e.eq_ignore_ascii_case("pdf")) && p.exists());

    // 3. Configurar las opciones nativas de la ventana de la aplicación
    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Facil PDF Reader")
            .with_inner_size([800.0, 600.0])
            .with_min_inner_size([500.0, 380.0])
            // Intentar usar decoración nativa con soporte para bordes redondeados y barra oscura
            .with_active(true),
        persist_window: true, // Recordar tamaño y posición de la ventana entre sesiones
        ..Default::default()
    };

    // 4. Inicializar eframe e iniciar el loop de ejecución de la GUI
    eframe::run_native(
        "Facil PDF Reader",
        native_options,
        Box::new(move |cc| Ok(Box::new(app::PdfReaderApp::new(cc, initial_file)))),
    )
}
