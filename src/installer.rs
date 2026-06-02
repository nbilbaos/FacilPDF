use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use flate2::read::GzDecoder;
use tar::Archive;

const PDFIUM_URL: &str = "https://github.com/bblanchon/pdfium-binaries/releases/latest/download/pdfium-win-x64.tgz";

/// Devuelve la ruta canónica de `pdfium.dll`: junto al ejecutable de la aplicación.
/// Resolverla contra el binario (y no contra el directorio de trabajo) evita que la
/// app no encuentre la librería —o la vuelva a descargar— al lanzarse desde otra carpeta.
pub fn pdfium_dll_path() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            return dir.join("pdfium.dll");
        }
    }
    PathBuf::from("pdfium.dll")
}

/// Asegura que `pdfium.dll` esté disponible junto al ejecutable.
/// Si no existe, inicia el proceso de descarga automática desde GitHub.
pub fn ensure_pdfium_installed() {
    let target = pdfium_dll_path();
    if target.exists() {
        println!("[Installer] pdfium.dll detectado en {:?}.", target);
        return;
    }
    // Compatibilidad con ejecución en desarrollo: si existe en el directorio de
    // trabajo (p. ej. la raíz del proyecto durante `cargo run`), reutilizarla.
    if Path::new("pdfium.dll").exists() {
        println!("[Installer] pdfium.dll detectado en el directorio de trabajo.");
        return;
    }

    println!("[Installer] pdfium.dll no detectado. Iniciando descarga automática para Windows x64...");
    if let Err(e) = download_and_extract_pdfium(&target) {
        eprintln!("[Installer] Error crítico durante la descarga/extracción: {:?}", e);
        panic!(
            "Error: No se pudo obtener pdfium.dll automáticamente.\n\
             Por favor, asegúrate de tener conexión a Internet o descarga pdfium.dll manualmente y colócala en este directorio.\n\
             Detalle del error: {}",
            e
        );
    }
}

/// Descarga el paquete .tar.gz de pdfium-binaries, lo descomprime y extrae `pdfium.dll`
/// en la ruta `target` indicada.
fn download_and_extract_pdfium(target: &Path) -> Result<(), Box<dyn std::error::Error>> {
    println!("[Installer] Conectando a GitHub para descargar PDFium...");
    
    // Configurar cliente de red
    let agent = ureq::AgentBuilder::new()
        .timeout(std::time::Duration::from_secs(45))
        .build();
        
    let response = agent.get(PDFIUM_URL).call()?;
    
    if response.status() != 200 {
        return Err(format!(
            "Servidor devolvió código de error: {} {}",
            response.status(),
            response.status_text()
        )
        .into());
    }
    
    // Leer todo el cuerpo de la respuesta en un buffer en memoria
    let mut bytes = Vec::new();
    response.into_reader().read_to_end(&mut bytes)?;
    
    println!(
        "[Installer] Descarga exitosa ({} bytes). Extrayendo pdfium.dll...",
        bytes.len()
    );
    
    // Decodificar el flujo gzip
    let decompressed = GzDecoder::new(&bytes[..]);
    
    // Cargar el archivo tar
    let mut archive = Archive::new(decompressed);
    let mut found = false;
    
    for entry_result in archive.entries()? {
        let mut entry = entry_result?;
        let entry_path = entry.path()?;
        
        // Buscamos el archivo que termine en 'pdfium.dll' (suele estar bajo 'bin/pdfium.dll' en el tgz)
        if entry_path.to_string_lossy().ends_with("pdfium.dll") {
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut output_file = File::create(target)?;
            io::copy(&mut entry, &mut output_file)?;
            found = true;
            println!("[Installer] pdfium.dll extraída correctamente en {:?}.", target);
            break;
        }
    }
    
    if !found {
        return Err("No se encontró el binario 'pdfium.dll' dentro del archivo comprimido.".into());
    }
    
    Ok(())
}
