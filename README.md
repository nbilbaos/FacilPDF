# Facil PDF Reader

Un lector de PDF nativo para **Windows**, escrito en **Rust**, pensado para ser **rápido y simple de usar**. Usa [`egui`](https://github.com/emilk/egui)/`eframe` para la interfaz y el motor [PDFium](https://pdfium.googlesource.com/pdfium/) (vía [`pdfium-render`](https://github.com/ajrcarey/pdfium-render)) para el renderizado.

> El nombre de la ventana muestra el documento abierto con el formato `Facil PDF Reader - "nombre del documento"`.

## ✨ Características

**Visualización y navegación**
- **Scroll continuo** vertical entre páginas, con renderizado perezoso (solo las páginas visibles).
- **Índice / marcadores** del documento (TOC) clicable en la barra lateral.
- **Miniaturas** de páginas con carga perezosa.
- Navegación por teclado, ratón, número de página o haciendo clic en miniaturas/índice.
- **Enlaces clicables** dentro del PDF: internos (saltan de página) y externos (abren el navegador).

**Zoom y ajuste**
- Zoom fluido con re-render diferido para máxima nitidez.
- **Zoom centrado en el cursor** (`Ctrl` + rueda del ratón).
- Modos *Ajustar Ancho* / *Ajustar Alto*, porcentaje editable y botón de tamaño real (1:1).
- **Nitidez consciente del DPI**: el render respeta el escalado de pantalla de Windows para que el texto se vea definido en monitores HiDPI/4K.

**Búsqueda**
- Búsqueda de texto (`Ctrl + F`) con **resaltado** de coincidencias y navegación entre ellas.

**Calidad e imagen** (panel de ⚙ Ajustes)
- Multiplicador de calidad (supermuestreo), suavizado LCD subpixel, modo imprenta, escala de grises, **modo nocturno** (invertir colores) y mostrar/ocultar anotaciones y formularios.

**Comodidad**
- Abrir un PDF por **doble clic** (asociación de archivo) o como **argumento de línea de comandos**.
- **Archivos recientes** y recordatorio de la **última página vista** por documento.
- Recuerda el **tamaño y posición de la ventana** entre sesiones.
- **Tema claro/oscuro** conmutable y persistente.

**Impresión**
- Diálogo de impresión nativo de Windows con selección de impresora y rango de páginas, con repliegue al visor predeterminado si fuera necesario.

## ⌨️ Atajos

| Atajo | Acción |
|---|---|
| `Ctrl + O` | Abrir PDF |
| `Ctrl + P` | Imprimir |
| `Ctrl + F` | Buscar |
| `←` / `→`, `RePág` / `AvPág` | Página anterior / siguiente |
| `Ctrl` + `+` / `-` | Acercar / alejar |
| `Ctrl` + rueda | Zoom centrado en el cursor |

## 🛠️ Compilar y ejecutar

Requisitos: [Rust](https://rustup.rs/) (edición 2024) y Windows 10/11 (x64).

```bash
# Ejecutar en modo desarrollo
cargo run

# Abrir un PDF directamente
cargo run -- "C:\ruta\al\documento.pdf"

# Compilar binario optimizado para distribución
cargo build --release
# Resultado en: target/release/
```

> **pdfium.dll**: la aplicación descarga automáticamente `pdfium.dll` (compilación de [bblanchon/pdfium-binaries](https://github.com/bblanchon/pdfium-binaries)) en el primer arranque y la coloca junto al ejecutable. Por eso **no** se versiona en este repositorio. Se necesita conexión a Internet la primera vez (o colocar manualmente `pdfium.dll` junto al binario).

## 🧱 Arquitectura

- **Hilo de render dedicado** ([`src/pdf_renderer.rs`](src/pdf_renderer.rs)): única instancia de PDFium del proceso. La GUI se comunica con él por canales (comandos/respuestas), con *coalescing* de peticiones para evitar trabajo obsoleto.
- **Caché LRU de texturas** + *prefetch* de páginas vecinas y render progresivo (baja → alta resolución) para una navegación instantánea.
- **GUI** ([`src/app.rs`](src/app.rs)): estado de la aplicación, viewport de scroll continuo, paneles y persistencia ligera del estado.
- **Instalador** ([`src/installer.rs`](src/installer.rs)): resuelve/descarga `pdfium.dll` junto al ejecutable.

## 📦 Dependencias principales

`eframe`/`egui` (GUI, wgpu), `pdfium-render` (motor PDF), `image`, `rfd` (diálogos de archivo), `ureq` + `flate2` + `tar` (descarga de PDFium).

---

Hecho con Rust 🦀
