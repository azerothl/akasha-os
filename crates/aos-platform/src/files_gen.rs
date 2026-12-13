//! Génération de fichiers (md/txt/json/csv/png/pdf) — Preview PC.9.

use image::{ImageBuffer, Rgb, RgbImage};

#[derive(Debug)]
pub enum GenError {
    Unsupported(String),
    Io(String),
}

impl std::fmt::Display for GenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported(s) | Self::Io(s) => write!(f, "{s}"),
        }
    }
}

/// Produit les octets du fichier demandé.
pub fn generate(format: &str, content: &str, title: Option<&str>) -> Result<Vec<u8>, GenError> {
    match format.to_ascii_lowercase().as_str() {
        "md" | "txt" | "csv" => Ok(content.as_bytes().to_vec()),
        "json" => {
            // Valide ou encapsule.
            if serde_json::from_str::<serde_json::Value>(content).is_ok() {
                Ok(content.as_bytes().to_vec())
            } else {
                Ok(serde_json::json!({ "text": content })
                    .to_string()
                    .into_bytes())
            }
        }
        "png" => generate_png(content, title),
        "pdf" => generate_pdf(content, title),
        "mp3" | "wav" | "mp4" | "webm" | "audio" | "video" => Err(GenError::Unsupported(
            "génération audio/vidéo non disponible en Preview 0.1 (vague 2)".into(),
        )),
        other => Err(GenError::Unsupported(format!("format inconnu: {other}"))),
    }
}

fn generate_png(content: &str, title: Option<&str>) -> Result<Vec<u8>, GenError> {
    let w = 640u32;
    let h = 360u32;
    let mut img: RgbImage = ImageBuffer::from_pixel(w, h, Rgb([24, 28, 36]));
    // Barre titre
    for x in 0..w {
        for y in 0..40 {
            img.put_pixel(x, y, Rgb([40, 80, 140]));
        }
    }
    // « Texte » simulé : lignes proportionnelles au contenu (pas de font raster
    // complète — motif déterministe pour artefact visible).
    let label = title.unwrap_or("Akasha OS");
    draw_bars(
        &mut img,
        20,
        60,
        label.len() as u32 * 8 + 40,
        16,
        Rgb([220, 220, 230]),
    );
    let lines: Vec<&str> = content.lines().take(12).collect();
    for (i, line) in lines.iter().enumerate() {
        let y = 100 + (i as u32) * 18;
        let width = (line.len() as u32 * 6).min(w - 40);
        draw_bars(&mut img, 20, y, width.max(8), 10, Rgb([180, 190, 200]));
    }
    let mut buf = Vec::new();
    let mut cursor = std::io::Cursor::new(&mut buf);
    img.write_to(&mut cursor, image::ImageFormat::Png)
        .map_err(|e| GenError::Io(e.to_string()))?;
    Ok(buf)
}

fn draw_bars(img: &mut RgbImage, x: u32, y: u32, w: u32, h: u32, color: Rgb<u8>) {
    let (iw, ih) = (img.width(), img.height());
    for yy in y..(y + h).min(ih) {
        for xx in x..(x + w).min(iw) {
            img.put_pixel(xx, yy, color);
        }
    }
}

fn generate_pdf(content: &str, title: Option<&str>) -> Result<Vec<u8>, GenError> {
    use lopdf::content::{Content, Operation};
    use lopdf::{dictionary, text_string, Document, Object, Stream};

    // Même moteur PDF que la lecture des pièces jointes dans aos-proto.
    let mut doc = Document::with_version("1.5");
    let font = dictionary! {
        "Type" => "Font", "Subtype" => "Type1",
        "BaseFont" => "Helvetica", "Encoding" => "WinAnsiEncoding",
    };
    let encoding = font
        .get_font_encoding(&doc)
        .map_err(|e| GenError::Io(e.to_string()))?;
    let show = |text: &str| {
        Operation::new(
            "Tj",
            vec![Object::string_literal(encoding.string_to_bytes(text))],
        )
    };
    let mm = |value: f32| Object::Real(value * 72.0 / 25.4);
    let mut operations = vec![
        Operation::new("BT", vec![]),
        Operation::new("Tf", vec!["F1".into(), 18.into()]),
        Operation::new("Td", vec![mm(20.0), mm(280.0)]),
        show(title.unwrap_or("Document Akasha OS")),
        Operation::new("Tf", vec!["F1".into(), 11.into()]),
    ];
    for (i, line) in content.lines().take(40).enumerate() {
        let offset = if i == 0 { -18.0 } else { -6.0 };
        operations.push(Operation::new("Td", vec![0.into(), mm(offset)]));
        operations.push(show(&line.chars().take(90).collect::<String>()));
    }
    operations.push(Operation::new("ET", vec![]));
    let stream = Content { operations }
        .encode()
        .map_err(|e| GenError::Io(e.to_string()))?;
    let contents = doc.add_object(Stream::new(dictionary! {}, stream));
    let font_id = doc.add_object(font);
    let pages = doc.new_object_id();
    let page = doc.add_object(dictionary! {
        "Type" => "Page", "Parent" => pages, "Contents" => contents,
        "MediaBox" => vec![0.into(), 0.into(), mm(210.0), mm(297.0)],
        "Resources" => dictionary! { "Font" => dictionary! { "F1" => font_id } },
    });
    doc.objects.insert(
        pages,
        Object::Dictionary(dictionary! {
            "Type" => "Pages", "Kids" => vec![page.into()], "Count" => 1,
        }),
    );
    let root = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages });
    let info = doc.add_object(dictionary! { "Title" => text_string(title.unwrap_or("Akasha OS")) });
    doc.trailer.set("Root", root);
    doc.trailer.set("Info", info);
    let mut buf = Vec::new();
    doc.save_to(&mut buf)
        .map_err(|e| GenError::Io(e.to_string()))?;
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::generate;

    #[test]
    fn pdf_round_trips_as_chat_attachment() {
        let title = "Bilan d’été";
        let body = "Résumé (démo) : 42 €\nDossier C:\\Documents";
        let bytes = generate("pdf", body, Some(title)).unwrap();
        let path = std::env::temp_dir().join(format!("aos-pdf-{}.pdf", std::process::id()));
        {
            use std::io::Write;
            let mut file = std::fs::File::create_new(&path).unwrap();
            file.write_all(&bytes).unwrap();
        }
        let result = aos_proto::chat_document::extract_document_text(path.to_str().unwrap());
        std::fs::remove_file(path).unwrap();
        let text = result.unwrap();
        for line in std::iter::once(title).chain(body.lines()) {
            assert!(text.contains(line), "{text:?}");
        }
    }

    #[test]
    fn pdf_preserves_preview_limits_and_default_title() {
        let body = format!(
            "{}overflow\n{}last visible\nextra line",
            "é".repeat(90),
            "line\n".repeat(38)
        );
        let bytes = generate("pdf", &body, None).unwrap();
        let doc = lopdf::Document::load_mem(&bytes).unwrap();
        assert_eq!(doc.get_pages().len(), 1);
        let text = doc.extract_text(&[1]).unwrap();
        assert!(text.contains("Document Akasha OS"));
        assert!(text.contains(&"é".repeat(90)));
        assert!(text.contains("last visible"));
        assert!(!text.contains("overflow"));
        assert!(!text.contains("extra line"));
    }
}
