use clap::Parser;
use image::ImageDecoder;
use walkdir::WalkDir;
use std::path::Path;
use std::env;
use anyhow::{Context, Result};
use rayon::prelude::*;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
struct Args {
    /// Directories to scan for images
    #[arg(short, long, env = "INPUT_PATHS", default_value = "./")]
    paths: String,

    /// Glob patterns to ignore
    #[arg(short, long, env = "INPUT_IGNORE", default_value = "node_modules/**, target/**, dist/**, .git/**")]
    ignore: String,

    /// Formats to generate
    #[arg(short, long, env = "INPUT_GENERATE_FORMATS", default_value = "avif, webp")]
    generate_formats: String,

    /// Responsive widths to generate (comma separated)
    #[arg(short, long, env = "INPUT_RESPONSIVE_WIDTHS", default_value = "")]
    responsive_widths: String,

    /// Inject lazy loading
    #[arg(short = 'l', long, env = "INPUT_INJECT_LAZY_LOADING", default_value = "true")]
    inject_lazy_loading: String,

    /// Wrap images that have generated variants in <picture>
    #[arg(long, env = "INPUT_INJECT_PICTURE", default_value = "true")]
    inject_picture: String,

    /// Quality for AVIF/WebP/JPEG encoding (1-100)
    #[arg(short, long, env = "INPUT_QUALITY", default_value = "75")]
    quality: f32,

    /// PNG optimization level (0-6, higher = slower but smaller)
    #[arg(long, env = "INPUT_PNG_LEVEL", default_value = "2")]
    png_level: u8,

    /// Re-encode JPEG originals in place at the given quality. Lossy: every run
    /// degrades the file and drops EXIF/ICC/orientation metadata. Off by default.
    #[arg(long, env = "INPUT_LOSSY_JPEG", default_value = "false")]
    lossy_jpeg: String,

    /// "optimize" (default) rewrites files. "check" changes nothing and exits non-zero
    /// when any image could be optimized further.
    #[arg(long, env = "INPUT_MODE", default_value = "optimize")]
    mode: String,
}

struct Stats {
    original_size: u64,
    saved_bytes: u64,
    generated_bytes: u64,
    files_count: usize,
    file_reports: Vec<FileReport>,
}

struct FileReport {
    path: String,
    original_size: u64,
    saved_bytes: u64,
    generated_formats: Vec<String>,
}

/// Returns true for check mode, false for optimize mode.
fn parse_mode(mode: &str) -> Result<bool> {
    match mode {
        "optimize" => Ok(false),
        "check" => Ok(true),
        other => anyhow::bail!("mode must be optimize or check, got {:?}", other),
    }
}

/// Files an optimize run would shrink (used by check mode).
fn unoptimized_files(stats: &Stats) -> Vec<&FileReport> {
    stats.file_reports.iter().filter(|fr| fr.saved_bytes > 0).collect()
}

fn main() -> Result<()> {
    let args = Args::parse();
    anyhow::ensure!(args.quality.is_finite() && (1.0..=100.0).contains(&args.quality), "quality must be finite and between 1 and 100");
    anyhow::ensure!(args.png_level <= 6, "png-level must be between 0 and 6");
    anyhow::ensure!(args.lossy_jpeg == "true" || args.lossy_jpeg == "false", "lossy-jpeg must be true or false");
    
    let check = parse_mode(&args.mode)?;

    // Parse paths
    let paths: Vec<&str> = args.paths.split(',').map(|s| s.trim()).collect();
    anyhow::ensure!(paths.iter().all(|path| !path.is_empty()), "paths must not contain empty entries");

    // Build glob matcher for ignore patterns
    let mut glob_builder = globset::GlobSetBuilder::new();
    for pattern in args.ignore.split(',').map(|s| s.trim()) {
        if !pattern.is_empty() {
            let glob = globset::Glob::new(pattern)
                .with_context(|| format!("Invalid ignore pattern: {}", pattern))?;
            glob_builder.add(glob);
        }
    }
    let ignore_globs = glob_builder.build().context("Failed to build ignore patterns")?;
    
    // Parse formats
    let formats: Vec<&str> = args.generate_formats.split(',').map(|s| s.trim()).collect();
    let gen_avif = formats.contains(&"avif");
    let gen_webp = formats.contains(&"webp");

    // Parse responsive widths
    let responsive_widths: Vec<u32> = args.responsive_widths
        .split(',')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| {
            let width: u32 = s.parse().with_context(|| format!("Invalid responsive width: {}", s))?;
            anyhow::ensure!(width > 0, "responsive widths must be positive");
            Ok(width)
        })
        .collect::<Result<Vec<_>>>()?;

    println!("ImgZen Starting{}...", if check { " (check mode, no files will be changed)" } else { "" });
    println!("Scanning paths: {:?}", paths);
    if !responsive_widths.is_empty() {
        println!("Responsive widths: {:?}", responsive_widths);
    }
    
    let stats = Arc::new(Mutex::new(Stats {
        original_size: 0,
        saved_bytes: 0,
        generated_bytes: 0,
        files_count: 0,
        file_reports: Vec::new(),
    }));

    // Collect all image files
    let mut image_files = Vec::new();
    for path in &paths {
        for entry in WalkDir::new(path) {
            let entry = entry.with_context(|| format!("Failed to traverse {:?}", path))?;
            let path = entry.path();
            if path.is_file() && !is_ignored(path, &ignore_globs) {
                if let Some(ext) = path.extension().and_then(|s| s.to_str()) {
                    let ext = ext.to_lowercase();
                    if ["jpg", "jpeg", "png"].contains(&ext.as_str()) && !is_resized_copy(path, &responsive_widths) {
                        image_files.push(path.to_owned());
                    }
                }
            }
        }
    }

    println!("Found {} images.", image_files.len());

    let quality = args.quality;
    let png_level = args.png_level;
    let lossy_jpeg = args.lossy_jpeg == "true";

    let failures = AtomicUsize::new(0);
    image_files.par_iter().for_each(|path| {
        if let Err(e) = process_image(path, gen_avif, gen_webp, &responsive_widths, quality, png_level, lossy_jpeg, check, &stats) {
            failures.fetch_add(1, Ordering::Relaxed);
            eprintln!("Failed to process {:?}: {}", path, e);
        }
    });

    // HTML rewriting: lazy loading and <picture> wrapping
    let picture = args.inject_picture == "true";
    if !check && (args.inject_lazy_loading == "true" || picture) {
        println!("Rewriting HTML...");
        // Collect HTML files
        let mut html_files = Vec::new();
        for path in &paths {
             for entry in WalkDir::new(path) {
                let entry = entry.with_context(|| format!("Failed to traverse {:?}", path))?;
                let path = entry.path();
                if path.is_file() && !is_ignored(path, &ignore_globs) {
                    if let Some(ext) = path.extension().and_then(|s| s.to_str()) {
                        let ext = ext.to_lowercase();
                        if ext == "html" || ext == "htm" {
                            html_files.push(path.to_owned());
                        }
                    }
                }
             }
        }

        let lazy = args.inject_lazy_loading == "true";
        let picture_widths = if picture { Some(responsive_widths.as_slice()) } else { None };
        html_files.par_iter().for_each(|path| {
            if let Err(e) = rewrite_html(path, lazy, picture_widths) {
                failures.fetch_add(1, Ordering::Relaxed);
                eprintln!("Failed to rewrite HTML in {:?}: {}", path, e);
            }
        });
    }

    let final_stats = stats.lock().unwrap();
    let failed_count = failures.load(Ordering::Relaxed);
    if failed_count == 0 {
        println!("{}", if check { "Check complete." } else { "Optimization complete!" });
    } else {
        eprintln!("Optimization finished with {} failed operation(s).", failed_count);
    }
    let pending = if check { unoptimized_files(&final_stats) } else { Vec::new() };
    if check {
        for fr in &pending {
            println!("Could save {}: {}", humansize::format_size(fr.saved_bytes, humansize::DECIMAL), fr.path);
        }
    }
    println!("Processed {} files.", final_stats.files_count);
    println!("Original Size: {}", humansize::format_size(final_stats.original_size, humansize::DECIMAL));
    println!("Saved: {}", humansize::format_size(final_stats.saved_bytes, humansize::DECIMAL));
    println!("Generated Assets: {}", humansize::format_size(final_stats.generated_bytes, humansize::DECIMAL));

    // GitHub Actions Output
    if env::var("GITHUB_ACTIONS").is_ok() {
        // Build per-file table
        let mut file_table = String::from("| File | Original | Saved | Original re-encode saved | Formats |\n|---|---|---|---|---|\n");
        for fr in &final_stats.file_reports {
            let formats = if fr.generated_formats.is_empty() {
                "-".to_string()
            } else {
                fr.generated_formats.join(", ")
            };
            file_table.push_str(&format!(
                "| {} | {} | {} | {} | {} |\n",
                fr.path,
                humansize::format_size(fr.original_size, humansize::DECIMAL),
                humansize::format_size(fr.saved_bytes, humansize::DECIMAL),
                format_saved_percent(fr.original_size, fr.saved_bytes),
                formats
            ));
        }

        let mut report = format!(
            "### ImgZen {} Report\n\n\
            | Metric | Value |\n|---|---|\n\
            | Processed Files | {} |\n\
            | Original Size | {} |\n\
            | **Saved Size** | **{}** |\n\
            | Generated Assets | {} |\n\n\
            <details>\n<summary>Per-file details</summary>\n\n{}\n</details>",
            if check { "Check" } else { "Optimization" },
            final_stats.files_count,
            humansize::format_size(final_stats.original_size, humansize::DECIMAL),
            humansize::format_size(final_stats.saved_bytes, humansize::DECIMAL),
            humansize::format_size(final_stats.generated_bytes, humansize::DECIMAL),
            file_table
        );

        if failed_count > 0 {
            report.push_str(&format!("\n\n**Incomplete:** {} operation(s) failed. See logs for details.\n", failed_count));
        }

        // Write to GITHUB_OUTPUT (replaces deprecated ::set-output)
        if let Ok(output_path) = env::var("GITHUB_OUTPUT") {
            use std::io::Write;
            if let Ok(mut file) = std::fs::OpenOptions::new().append(true).open(&output_path) {
                let _ = writeln!(file, "saved-size={}", humansize::format_size(final_stats.saved_bytes, humansize::DECIMAL));
                // Write multiline report using heredoc syntax
                let _ = writeln!(file, "report<<EOF\n{}\nEOF", report);
            }
        }

        if let Ok(summary_file) = env::var("GITHUB_STEP_SUMMARY") {
             let _ = std::fs::write(&summary_file, &report);
        }
    }
    
    anyhow::ensure!(failed_count == 0, "{} optimization operation(s) failed", failed_count);
    anyhow::ensure!(pending.is_empty(), "{} image(s) are not optimized. Run ImgZen in optimize mode to fix them.", pending.len());
    Ok(())
}

/// True when `path` matches an ignore pattern.
fn is_ignored(path: &Path, ignore: &globset::GlobSet) -> bool {
    // WalkDir keeps the root's "./" prefix, which "node_modules/**" would never match.
    ignore.is_match(path.strip_prefix("./").unwrap_or(path))
}

/// True when `path` is a `photo-640.png` that this run would generate from `photo.png`.
/// Treating it as a source would create `photo-640-320.png` and so on with every run.
fn is_resized_copy(path: &Path, widths: &[u32]) -> bool {
    let (Some(stem), Some(ext)) = (path.file_stem().and_then(|s| s.to_str()), path.extension().and_then(|s| s.to_str())) else {
        return false;
    };
    let Some((source_stem, suffix)) = stem.rsplit_once('-') else {
        return false;
    };
    widths.iter().any(|w| {
        w.to_string() == suffix
            && oriented_width(&path.with_file_name(format!("{}.{}", source_stem, ext))).is_ok_and(|source| source > *w)
    })
}

/// Decodes an image with its EXIF orientation applied, because the generated files carry no EXIF.
fn load_image(path: &Path) -> Result<image::DynamicImage> {
    let mut decoder = image::ImageReader::open(path)?.into_decoder()?;
    // image::open does this check, but DynamicImage::from_decoder does not
    let mut limits = image::Limits::default();
    limits.reserve(decoder.total_bytes())?;
    decoder.set_limits(limits)?;
    let orientation = decoder.orientation()?;
    let mut img = image::DynamicImage::from_decoder(decoder)?;
    img.apply_orientation(orientation);
    Ok(img)
}

/// Displayed width of an image, read from its header.
fn oriented_width(path: &Path) -> Result<u32> {
    use image::metadata::Orientation::{Rotate270, Rotate270FlipH, Rotate90, Rotate90FlipH};
    let mut decoder = image::ImageReader::open(path)?.into_decoder()?;
    let (width, height) = decoder.dimensions();
    Ok(match decoder.orientation()? {
        Rotate90 | Rotate270 | Rotate90FlipH | Rotate270FlipH => height,
        _ => width,
    })
}

/// Candidate srcset entries (url, width) for one generated format of `src`, widest last.
/// Only files that exist next to the HTML are listed, because the encoders skip variants
/// that are not smaller than their source.
fn variant_srcset(src: &str, ext: &str, base_dir: &Path, orig_width: u32, widths: &[u32]) -> Option<String> {
    let dot = src.rfind('.')?;
    let (stem, _) = src.split_at(dot);
    let mut entries: Vec<(String, u32)> = Vec::new();
    for &w in widths {
        if w < orig_width {
            let url = format!("{}-{}.{}", stem, w, ext);
            if base_dir.join(&url).is_file() {
                entries.push((url, w));
            }
        }
    }
    let url = format!("{}.{}", stem, ext);
    if base_dir.join(&url).is_file() {
        entries.push((url, orig_width));
    }
    if entries.is_empty() {
        return None;
    }
    entries.sort_by_key(|(_, w)| *w);
    entries.dedup_by_key(|(_, w)| *w);
    Some(entries.iter().map(|(u, w)| format!("{} {}w", u, w)).collect::<Vec<_>>().join(", "))
}

/// Builds the `<picture><source>...` opening for a local raster `src`, or None when no variants exist.
fn picture_open(src: &str, sizes: Option<&str>, base_dir: &Path, widths: &[u32]) -> Option<String> {
    let lower = src.to_lowercase();
    if src.is_empty()
        || src.contains("://")
        || src.starts_with('/')
        || src.starts_with("data:")
        || src.contains(['?', '#', '%'])
        || !(lower.ends_with(".jpg") || lower.ends_with(".jpeg") || lower.ends_with(".png"))
    {
        return None;
    }
    let orig_width = oriented_width(&base_dir.join(src)).ok()?;
    let mut html = String::new();
    for (ext, mime) in [("avif", "image/avif"), ("webp", "image/webp")] {
        if let Some(srcset) = variant_srcset(src, ext, base_dir, orig_width, widths) {
            html.push_str(&format!("<source type=\"{}\" srcset=\"{}\"", mime, srcset));
            if let Some(sizes) = sizes {
                html.push_str(&format!(" sizes=\"{}\"", sizes.replace('"', "&quot;")));
            }
            html.push('>');
        }
    }
    if html.is_empty() {
        None
    } else {
        Some(format!("<picture>{}", html))
    }
}

/// Rewrites one HTML document: optional `loading="lazy"`, optional `<picture>` wrapping.
/// `picture_widths` is `Some(responsive widths)` to wrap images, `None` to leave them alone.
/// Images already inside a `<picture>` or carrying their own `srcset` are never wrapped,
/// which keeps repeated runs idempotent.
fn rewrite_html_str(content: &str, base_dir: &Path, lazy: bool, picture_widths: Option<&[u32]>) -> Result<String> {
    use lol_html::html_content::ContentType;
    use lol_html::{element, end_tag, HtmlRewriter, Settings};
    use std::cell::Cell;
    use std::rc::Rc;

    let mut output = Vec::new();
    let picture_depth = Rc::new(Cell::new(0usize));

    let mut rewriter = HtmlRewriter::new(
        Settings::new()
            .append_element_content_handler(element!("picture", {
                let depth = Rc::clone(&picture_depth);
                move |el| {
                    depth.set(depth.get() + 1);
                    let depth = Rc::clone(&depth);
                    el.on_end_tag(end_tag!(move |_| {
                        depth.set(depth.get().saturating_sub(1));
                        Ok(())
                    }))?;
                    Ok(())
                }
            }))
            .append_element_content_handler(element!("img", |el| {
                if let Some(widths) = picture_widths {
                    if picture_depth.get() == 0 && el.get_attribute("srcset").is_none() {
                        if let Some(src) = el.get_attribute("src") {
                            let sizes = el.get_attribute("sizes");
                            if let Some(open) = picture_open(&src, sizes.as_deref(), base_dir, widths) {
                                el.before(&open, ContentType::Html);
                                el.after("</picture>", ContentType::Html);
                            }
                        }
                    }
                }
                if lazy && el.get_attribute("loading").is_none() {
                    el.set_attribute("loading", "lazy")?;
                }
                Ok(())
            })),
        |c: &[u8]| {
            output.extend_from_slice(c);
        },
    );
    rewriter.write(content.as_bytes())?;
    rewriter.end()?;

    Ok(String::from_utf8(output)?)
}

fn rewrite_html(path: &Path, lazy: bool, picture_widths: Option<&[u32]>) -> Result<()> {
    let content = std::fs::read_to_string(path)?;
    let base_dir = path.parent().unwrap_or_else(|| Path::new("."));
    let new_content = rewrite_html_str(&content, base_dir, lazy, picture_widths)?;
    if new_content != content {
        std::fs::write(path, new_content)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn process_image(path: &Path, gen_avif: bool, gen_webp: bool, responsive_widths: &[u32], quality: f32, png_level: u8, lossy_jpeg: bool, check: bool, stats: &Arc<Mutex<Stats>>) -> Result<()> {
    // Load image
    let img = load_image(path).with_context(|| format!("Failed to open image {:?}", path))?;
    let metadata = std::fs::metadata(path)?;
    let original_bytes = std::fs::read(path)?;
    let original_size = metadata.len();

    // Optimize Original (PNG or JPEG)
    let mut saved_here = 0;
    if let Some(ext) = path.extension().and_then(|s| s.to_str()) {
        let ext_lower = ext.to_lowercase();
        if ext_lower == "png" {
             let options = oxipng::Options::from_preset(png_level);
             if let Ok(optimized_data) = oxipng::optimize_from_memory(&original_bytes, &options) {
                 if optimized_data.len() < original_bytes.len() {
                     if !check {
                         std::fs::write(path, &optimized_data)?;
                     }
                     saved_here = original_size as u64 - optimized_data.len() as u64;
                 }
             }
        } else if (ext_lower == "jpg" || ext_lower == "jpeg") && lossy_jpeg {
            // Opt-in only (--lossy-jpeg): this decodes to RGB and re-encodes, which loses
            // quality on every run and drops EXIF, ICC profile and orientation metadata.
            // By default JPEG originals are left byte-for-byte untouched.
            let rgb = img.to_rgb8();
            let (w, h) = (img.width() as usize, img.height() as usize);
            let jpeg_result: Option<Vec<u8>> = (|| {
                let mut comp = mozjpeg::Compress::new(mozjpeg::ColorSpace::JCS_RGB);
                comp.set_size(w, h);
                comp.set_quality(quality);
                let mut output = Vec::new();
                let mut started = comp.start_compress(&mut output).ok()?;
                let _ = started.write_scanlines(rgb.as_raw());
                started.finish().ok()?;
                Some(output)
            })();
            if let Some(optimized_data) = jpeg_result {
                if optimized_data.len() < original_bytes.len() {
                    if !check {
                        std::fs::write(path, &optimized_data)?;
                    }
                    saved_here = original_size as u64 - optimized_data.len() as u64;
                }
            }
        }
    }

    // Check mode only measures: no variants, no resized copies.
    if check {
        let mut s = stats.lock().unwrap();
        s.original_size += original_size;
        s.saved_bytes += saved_here;
        s.files_count += 1;
        s.file_reports.push(FileReport {
            path: path.to_string_lossy().to_string(),
            original_size,
            saved_bytes: saved_here,
            generated_formats: Vec::new(),
        });
        return Ok(());
    }

    let (width, height) = (img.width(), img.height());
    let rgba = img.to_rgba8();

    let mut generated_size = 0;

    // Helper to generate formats for a buffer (skip if larger than source)
    // Returns (generated_size, list of formats generated)
    let save_formats = |stem_path: &Path, img_rgba: &image::RgbaImage, w: u32, h: u32, source_size: u64| -> Result<(u64, Vec<String>)> {
        let mut gen_size = 0;
        let mut formats_generated = Vec::new();

        if gen_webp {
            let webp_path = stem_path.with_extension("webp");
            let encoder = webp::Encoder::from_rgba(img_rgba, w, h);
            let webp_data = encoder.encode(quality);
            // Only write if smaller than source
            if (webp_data.len() as u64) < source_size {
                std::fs::write(&webp_path, &*webp_data)?;
                gen_size += webp_data.len() as u64;
                formats_generated.push("webp".to_string());
            }
        }

        if gen_avif {
             let avif_path = stem_path.with_extension("avif");
             use rgb::FromSlice;
             let pixels = img_rgba.as_raw().as_rgba();
             let img_buffer = imgref::Img::new(pixels, w as usize, h as usize);
             let encoder = ravif::Encoder::new().with_quality(quality).with_speed(4);
             let result = encoder.encode_rgba(img_buffer)
                .map_err(|e| anyhow::anyhow!("AVIF encoding failed: {:?}", e))?;
             // Only write if smaller than source
             if (result.avif_file.len() as u64) < source_size {
                 std::fs::write(&avif_path, &result.avif_file)?;
                 gen_size += result.avif_file.len() as u64;
                 formats_generated.push("avif".to_string());
             }
        }
        Ok((gen_size, formats_generated))
    };

    // Generate for original size
    let mut all_formats = Vec::new();
    let (gen_size, formats) = save_formats(path, &rgba, width, height, original_size)?;
    generated_size += gen_size;
    all_formats.extend(formats);

    // Generate Responsive Versions
    for &target_width in responsive_widths {
        if width > target_width {
            let filter = image::imageops::FilterType::Lanczos3;
            let resized = image::imageops::resize(&img, target_width, ((height as f64 * (target_width as f64 / width as f64)).round() as u32).max(1), filter);
            // resized returns RgbaImage (ImageBuffer)
            
            // Construct new filename: stem-width.ext
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                if let Some(ext) = path.extension().and_then(|s| s.to_str()) {
                    let new_filename = format!("{}-{}.{}", stem, target_width, ext);
                    let new_path = path.with_file_name(new_filename);
                    
                    // Save the resized copy in the original format
                    if ext.eq_ignore_ascii_case("png") {
                        resized.save(&new_path)?;
                        let png = std::fs::read(&new_path)?;
                        if let Ok(optimized) = oxipng::optimize_from_memory(&png, &oxipng::Options::from_preset(png_level)) {
                            if optimized.len() < png.len() {
                                std::fs::write(&new_path, &optimized)?;
                            }
                        }
                    } else {
                        // JPEG has no alpha channel, so the encoder rejects RGBA
                        image::DynamicImage::ImageRgba8(resized.clone()).into_rgb8().save(&new_path)?;
                    }
                    generated_size += std::fs::metadata(&new_path)?.len();

                    // Save modernized formats for resized
                    let _resized_path_base = path.with_file_name(format!("{}-{}", stem, target_width)); // base for extension replacement
                    // Wait, save_formats takes path with extension effectively or stem?
                    // My helper uses with_extension on the input path.
                    // If I pass 'foo-640.jpg', with_extension("webp") -> 'foo-640.webp'. Correct.
                    
                    let resized_size = std::fs::metadata(&new_path)?.len();
                    let (gen_size, _) = save_formats(&new_path, &resized, resized.width(), resized.height(), resized_size)?;
                    generated_size += gen_size;
                }
            }
        }
    }
    
    {
        let mut s = stats.lock().unwrap();
        s.original_size += original_size;
        s.saved_bytes += saved_here;
        s.generated_bytes += generated_size;
        s.files_count += 1;
        s.file_reports.push(FileReport {
            path: path.to_string_lossy().to_string(),
            original_size,
            saved_bytes: saved_here,
            generated_formats: all_formats,
        });
    }

    Ok(())
}

// fn saved_len(path: &Path) -> Result<usize> {
//    Ok(std::fs::metadata(path)?.len() as usize)
// }

/// Share of the original size recovered by the in-place re-encode, e.g. "12.5%".
/// Returns "-" for a zero original size so the table never shows NaN or divides by zero.
fn format_saved_percent(original_size: u64, saved_bytes: u64) -> String {
    if original_size == 0 {
        return "-".to_string();
    }
    format!("{:.1}%", saved_bytes as f64 / original_size as f64 * 100.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_percent_formats_one_decimal() {
        assert_eq!(format_saved_percent(1000, 125), "12.5%");
        assert_eq!(format_saved_percent(1000, 1000), "100.0%");
    }

    #[test]
    fn saved_percent_zero_saved_is_zero_percent() {
        assert_eq!(format_saved_percent(1000, 0), "0.0%");
    }

    #[test]
    fn saved_percent_zero_original_has_no_nan() {
        assert_eq!(format_saved_percent(0, 0), "-");
        assert_eq!(format_saved_percent(0, 5), "-");
    }

    /// Fresh dir under target/ holding a 100x60 photo.png plus the given variant files.
    fn fixture(name: &str, variants: &[&str]) -> std::path::PathBuf {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("target").join("test-tmp").join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        image::RgbaImage::new(100, 60).save(dir.join("photo.png")).unwrap();
        for v in variants {
            std::fs::write(dir.join(v), b"x").unwrap();
        }
        dir
    }

    #[test]
    fn wraps_img_with_variants_in_picture() {
        let dir = fixture("wrap", &["photo.avif", "photo.webp", "photo-50.avif", "photo-50.webp"]);
        let html = r#"<p><img class="hero" src="photo.png" alt="A"></p>"#;
        let out = rewrite_html_str(html, &dir, true, Some(&[50])).unwrap();
        assert_eq!(
            out,
            concat!(
                r#"<p><picture>"#,
                r#"<source type="image/avif" srcset="photo-50.avif 50w, photo.avif 100w">"#,
                r#"<source type="image/webp" srcset="photo-50.webp 50w, photo.webp 100w">"#,
                r#"<img class="hero" src="photo.png" alt="A" loading="lazy"></picture></p>"#
            )
        );
    }

    #[test]
    fn only_lists_variants_that_exist() {
        let dir = fixture("partial", &["photo.webp"]);
        let out = rewrite_html_str(r#"<img src="photo.png">"#, &dir, false, Some(&[50])).unwrap();
        assert_eq!(
            out,
            r#"<picture><source type="image/webp" srcset="photo.webp 100w"><img src="photo.png"></picture>"#
        );
    }

    #[test]
    fn leaves_images_without_variants_unchanged() {
        let dir = fixture("none", &[]);
        let html = r#"<img src="photo.png"><img src="missing.png"><img src="https://x.test/a.png"><img src="data:image/png;base64,AA==">"#;
        let out = rewrite_html_str(html, &dir, false, Some(&[50])).unwrap();
        assert_eq!(out, html);
    }

    #[test]
    fn second_run_does_not_nest_pictures() {
        let dir = fixture("idem", &["photo.avif", "photo.webp"]);
        let once = rewrite_html_str(r#"<img src="photo.png">"#, &dir, true, Some(&[])).unwrap();
        let twice = rewrite_html_str(&once, &dir, true, Some(&[])).unwrap();
        assert_eq!(once, twice);
        assert_eq!(once.matches("<picture>").count(), 1);
    }

    #[test]
    fn skips_img_that_already_has_srcset_and_keeps_sizes() {
        let dir = fixture("srcset", &["photo.avif"]);
        let manual = r#"<img src="photo.png" srcset="photo.png 1x, photo@2x.png 2x">"#;
        assert_eq!(rewrite_html_str(manual, &dir, false, Some(&[])).unwrap(), manual);
        let sized = rewrite_html_str(r#"<img src="photo.png" sizes="50vw">"#, &dir, false, Some(&[])).unwrap();
        assert!(sized.contains(r#"<source type="image/avif" srcset="photo.avif 100w" sizes="50vw">"#), "{sized}");
    }

    #[test]
    fn disabled_picture_keeps_lazy_only() {
        let dir = fixture("off", &["photo.avif"]);
        let out = rewrite_html_str(r#"<img src="photo.png">"#, &dir, true, None).unwrap();
        assert_eq!(out, r#"<img src="photo.png" loading="lazy">"#);
    }

    /// Minimal valid JPEG with an APP1 (EXIF-like) and an APP2 (ICC-like) segment inserted after SOI.
    fn jpeg_with_metadata(dir: &Path, name: &str) -> (std::path::PathBuf, Vec<u8>) {
        let mut plain = std::io::Cursor::new(Vec::new());
        let mut rgb = image::RgbImage::new(64, 64);
        for (x, y, px) in rgb.enumerate_pixels_mut() {
            *px = image::Rgb([(x * 4) as u8, (y * 4) as u8, ((x + y) * 2) as u8]);
        }
        image::DynamicImage::ImageRgb8(rgb)
            .write_to(&mut plain, image::ImageFormat::Jpeg)
            .unwrap();
        let plain = plain.into_inner();
        let mut bytes = vec![0xFF, 0xD8];
        for (marker, payload) in [(0xE1u8, &b"Exif\0\0orientation-marker"[..]), (0xE2u8, &b"ICC_PROFILE\0\x01\x01fake"[..])] {
            bytes.extend_from_slice(&[0xFF, marker]);
            bytes.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
            bytes.extend_from_slice(payload);
        }
        bytes.extend_from_slice(&plain[2..]);
        let path = dir.join(name);
        std::fs::write(&path, &bytes).unwrap();
        (path, bytes)
    }

    fn empty_stats() -> Arc<Mutex<Stats>> {
        Arc::new(Mutex::new(Stats { original_size: 0, saved_bytes: 0, generated_bytes: 0, files_count: 0, file_reports: Vec::new() }))
    }

    #[test]
    fn default_run_leaves_jpeg_bytes_and_metadata_untouched() {
        let dir = fixture("jpeg-default", &[]);
        let (path, original) = jpeg_with_metadata(&dir, "photo.jpg");
        // quality 20 would shrink the file if it were re-encoded.
        process_image(&path, false, false, &[], 20.0, 2, false, false, &empty_stats()).unwrap();
        process_image(&path, false, false, &[], 20.0, 2, false, false, &empty_stats()).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), original);
    }

    #[test]
    fn lossy_opt_in_still_re_encodes_jpegs() {
        let dir = fixture("jpeg-lossy", &[]);
        let (path, original) = jpeg_with_metadata(&dir, "photo.jpg");
        process_image(&path, false, false, &[], 20.0, 2, true, false, &empty_stats()).unwrap();
        let after = std::fs::read(&path).unwrap();
        assert!(after.len() < original.len());
    }

    /// An unoptimized PNG (flat colour saved with the image crate's default encoder) that oxipng can shrink.
    fn loose_png(dir: &Path, name: &str) -> (std::path::PathBuf, Vec<u8>) {
        let path = dir.join(name);
        image::RgbaImage::from_pixel(200, 200, image::Rgba([10, 120, 200, 255])).save(&path).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        (path, bytes)
    }

    #[test]
    fn check_mode_reports_savings_without_touching_files() {
        let dir = fixture("check-png", &[]);
        let (path, original) = loose_png(&dir, "flat.png");
        let stats = empty_stats();
        process_image(&path, true, true, &[100], 75.0, 2, false, true, &stats).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), original, "check mode must not rewrite the original");
        assert!(stats.lock().unwrap().saved_bytes > 0, "check mode should report the bytes an optimize run would save");
        for extra in ["flat.webp", "flat.avif", "flat-100.png", "flat-100.webp"] {
            assert!(!dir.join(extra).exists(), "check mode must not create {extra}");
        }
    }

    #[test]
    fn optimize_mode_still_rewrites_the_same_png() {
        let dir = fixture("check-control", &[]);
        let (path, original) = loose_png(&dir, "flat.png");
        let stats = empty_stats();
        process_image(&path, false, false, &[], 75.0, 2, false, false, &stats).unwrap();
        assert!(std::fs::read(&path).unwrap().len() < original.len());
        assert_eq!(stats.lock().unwrap().saved_bytes as usize, original.len() - std::fs::read(&path).unwrap().len());
    }

    #[test]
    fn unoptimized_files_lists_only_files_with_savings() {
        let stats = Stats {
            original_size: 0,
            saved_bytes: 0,
            generated_bytes: 0,
            files_count: 2,
            file_reports: vec![
                FileReport { path: "a.png".into(), original_size: 100, saved_bytes: 0, generated_formats: vec![] },
                FileReport { path: "b.png".into(), original_size: 100, saved_bytes: 40, generated_formats: vec![] },
            ],
        };
        let found = unoptimized_files(&stats);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].path, "b.png");
    }

    #[test]
    fn responsive_resize_of_extreme_aspect_ratio_does_not_panic() {
        let dir = fixture("extreme-aspect", &[]);
        let path = dir.join("strip.png");
        image::RgbaImage::new(1000, 1).save(&path).unwrap();
        process_image(&path, false, false, &[100], 75.0, 2, false, false, &empty_stats()).unwrap();
        let resized = image::open(dir.join("strip-100.png")).unwrap();
        assert_eq!((resized.width(), resized.height()), (100, 1));
    }

    #[test]
    fn mode_parses_known_values_only() {
        assert_eq!(parse_mode("optimize").unwrap(), false);
        assert_eq!(parse_mode("check").unwrap(), true);
        assert!(parse_mode("dry-run").is_err());
    }

    fn globs(patterns: &[&str]) -> globset::GlobSet {
        let mut builder = globset::GlobSetBuilder::new();
        for p in patterns {
            builder.add(globset::Glob::new(p).unwrap());
        }
        builder.build().unwrap()
    }

    #[test]
    fn ignore_patterns_match_paths_with_leading_dot_slash() {
        let ignore = globs(&["node_modules/**"]);
        assert!(is_ignored(Path::new("./node_modules/x/dep.png"), &ignore));
        assert!(is_ignored(Path::new("node_modules/x/dep.png"), &ignore));
        assert!(!is_ignored(Path::new("./images/photo.png"), &ignore));
    }

    #[test]
    fn resized_copies_are_not_treated_as_sources() {
        let dir = fixture("resized-copies", &[]); // photo.png is 100px wide
        for name in ["photo-50.png", "photo-200.png", "other-50.png"] {
            image::RgbaImage::new(10, 10).save(dir.join(name)).unwrap();
        }
        assert!(is_resized_copy(&dir.join("photo-50.png"), &[50, 80, 200]));
        assert!(!is_resized_copy(&dir.join("photo-50.png"), &[]), "width not requested, so this is the user's own file");
        assert!(!is_resized_copy(&dir.join("photo-200.png"), &[50, 200]), "wider than the source, so never generated");
        assert!(!is_resized_copy(&dir.join("other-50.png"), &[50]), "no source image");
        assert!(!is_resized_copy(&dir.join("photo.png"), &[50]));
    }

    #[test]
    fn responsive_widths_work_for_jpegs() {
        let dir = fixture("jpeg-responsive", &[]);
        let (path, _) = jpeg_with_metadata(&dir, "shot.jpg");
        process_image(&path, false, true, &[32], 75.0, 2, false, false, &empty_stats()).unwrap();
        assert_eq!(image::image_dimensions(dir.join("shot-32.jpg")).unwrap(), (32, 32));
        assert!(dir.join("shot-32.webp").exists());
    }

    #[test]
    fn resized_pngs_are_already_optimized() {
        let dir = fixture("resized-optimized", &[]);
        let (path, _) = loose_png(&dir, "flat.png");
        process_image(&path, false, false, &[100], 75.0, 2, false, false, &empty_stats()).unwrap();
        let stats = empty_stats();
        process_image(&dir.join("flat-100.png"), false, false, &[], 75.0, 2, false, true, &stats).unwrap();
        assert_eq!(stats.lock().unwrap().saved_bytes, 0, "check mode must pass on files optimize mode wrote");
    }

    #[test]
    fn variants_respect_exif_orientation() {
        let dir = fixture("jpeg-rotated", &[]);
        let mut jpeg = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(image::RgbImage::new(200, 100))
            .write_to(&mut jpeg, image::ImageFormat::Jpeg)
            .unwrap();
        let jpeg = jpeg.into_inner();
        // Big-endian TIFF with a single IFD entry: Orientation (0x0112) = 6, rotate 90 degrees.
        let exif = b"Exif\0\0MM\0\x2a\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0\x06\0\0\0\0\0\0";
        let mut bytes = vec![0xFF, 0xD8, 0xFF, 0xE1];
        bytes.extend_from_slice(&((exif.len() + 2) as u16).to_be_bytes());
        bytes.extend_from_slice(exif);
        bytes.extend_from_slice(&jpeg[2..]);
        let path = dir.join("phone.jpg");
        std::fs::write(&path, &bytes).unwrap();

        process_image(&path, false, true, &[50], 75.0, 2, false, false, &empty_stats()).unwrap();
        assert_eq!(image::image_dimensions(dir.join("phone.webp")).unwrap(), (100, 200));
        assert_eq!(image::image_dimensions(dir.join("phone-50.jpg")).unwrap(), (50, 100));
        let html = rewrite_html_str(r#"<img src="phone.jpg">"#, &dir, false, Some(&[50])).unwrap();
        assert!(html.contains("phone.webp 100w"), "{html}");
    }

    #[test]
    fn oversized_images_are_rejected_before_allocating() {
        let dir = fixture("oversized", &[]);
        let path = dir.join("photo.png");
        let mut bytes = std::fs::read(&path).unwrap();
        // Claim 20000x20000 (1.6 GB decoded) in IHDR and fix up the chunk CRC.
        bytes[16..20].copy_from_slice(&20000u32.to_be_bytes());
        bytes[20..24].copy_from_slice(&20000u32.to_be_bytes());
        let crc = !bytes[12..29].iter().fold(!0u32, |crc, b| {
            (0..8).fold(crc ^ u32::from(*b), |c, _| if c & 1 == 1 { (c >> 1) ^ 0xEDB8_8320 } else { c >> 1 })
        });
        bytes[29..33].copy_from_slice(&crc.to_be_bytes());
        std::fs::write(&path, &bytes).unwrap();
        let err = load_image(&path).unwrap_err();
        assert!(matches!(err.downcast_ref::<image::ImageError>(), Some(image::ImageError::Limits(_))), "{err:?}");
    }
}
