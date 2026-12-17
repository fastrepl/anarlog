use anyhow::{Result, ensure};
use gpui::{FontId, FontRun, FontWeight, PlatformTextSystem, RenderGlyphParams, font, point, px};
use image::{GrayImage, Luma};
use std::borrow::Cow;

const SAMPLES: [&str; 3] = [
    "Design review · 서울 출시 준비",
    "Launch checklist · 출시 전 확인 사항",
    "언어 및 지역",
];
const SCALE: f32 = 2.0;
const EM: f32 = 22.0;

fn probe(
    text: &dyn PlatformTextSystem,
    family: &'static str,
    weight: FontWeight,
) -> Result<FontId> {
    let mut descriptor = font(family);
    descriptor.weight = weight;
    text.font_id(&descriptor)
}

fn draw(
    system: &dyn PlatformTextSystem,
    sample: &str,
    primary: FontId,
    mono: bool,
    image: &mut GrayImage,
    baseline: i32,
) -> Result<bool> {
    let runs = [FontRun {
        len: sample.len(),
        font_id: primary,
    }];
    let layout = system.layout_line(sample, px(EM), &runs);
    println!(
        "sample={sample:?} requested={primary:?} width={:.2} ascent={:.2} descent={:.2}",
        layout.width.as_f32(),
        layout.ascent.as_f32(),
        layout.descent.as_f32()
    );
    let mut seen = Vec::new();
    let mut missing = 0;
    let mut rasterized = 0;
    let mut fallback_ok = true;
    for run in layout.runs {
        for glyph in run.glyphs {
            let ch = sample[glyph.index..].chars().next().unwrap();
            seen.push(glyph.index);
            if glyph.id.0 == 0 {
                missing += 1;
                println!("MISSING {ch} face={:?}", run.font_id);
                continue;
            }
            if ch.is_whitespace() {
                continue;
            }
            if mono {
                if ch.is_ascii_alphabetic() {
                    fallback_ok &= run.font_id == primary;
                } else if ('가'..='힣').contains(&ch) {
                    fallback_ok &= run.font_id != primary;
                }
            }
            let params = RenderGlyphParams {
                font_id: run.font_id,
                glyph_id: glyph.id,
                font_size: px(EM),
                subpixel_variant: point(0, 0),
                scale_factor: SCALE,
                is_emoji: glyph.is_emoji,
                subpixel_rendering: false,
                dilation: 0,
            };
            let bounds = system.glyph_raster_bounds(&params)?;
            let (size, alpha) = system.rasterize_glyph(&params, bounds)?;
            let (w, h) = (size.width.0, size.height.0);
            let ink = alpha.iter().filter(|&&x| x != 0).count();
            println!(
                "  {ch} face={} glyph={} {w}x{h} ink={ink}",
                run.font_id.0, glyph.id.0
            );
            ensure!(w > 0 && h > 0 && ink > 0 && alpha.len() == (w * h) as usize);
            let x0 = 20 + (glyph.position.x.as_f32() * SCALE).round() as i32 + bounds.origin.x.0;
            let y0 =
                baseline + (glyph.position.y.as_f32() * SCALE).round() as i32 + bounds.origin.y.0;
            for y in 0..h {
                for x in 0..w {
                    let pixel = image.get_pixel_mut((x0 + x) as u32, (y0 + y) as u32);
                    pixel[0] = pixel[0].min(255 - alpha[(y * w + x) as usize]);
                }
            }
            rasterized += 1;
        }
    }
    let omitted = sample
        .char_indices()
        .filter(|(i, ch)| !ch.is_whitespace() && !seen.contains(i))
        .count();
    println!(
        "  missing={missing} omitted={omitted} rasterized={rasterized} faces_ok={fallback_ok}"
    );
    Ok(missing == 0 && omitted == 0 && fallback_ok)
}

fn main() -> Result<()> {
    let platform = gpui_platform::current_platform(!cfg!(windows));
    let text = platform.text_system();
    let text = text.as_ref();
    println!(
        "os={} weight=500 size={EM} scale={SCALE}",
        std::env::consts::OS
    );
    let names = || {
        text.all_font_names()
            .into_iter()
            .filter(|name| name.contains("Geist"))
            .collect::<Vec<_>>()
    };
    println!("before={:?}", names());
    text.add_fonts(vec![Cow::Borrowed(include_bytes!(
        "../GeistMono-Medium.ttf"
    ))])?;
    println!("after={:?}", names());
    let mut ok = true;
    let mono = probe(text, "Geist Mono", FontWeight::MEDIUM).or_else(|err| {
        println!("Geist Mono lookup failed: {err}");
        ok = false;
        probe(text, "Geist Mono Medium", FontWeight::MEDIUM)
    });
    let sans = probe(text, ".SystemUIFont", FontWeight::MEDIUM)?;
    println!("mono={mono:?} system={sans:?}");
    let mut image = GrayImage::from_pixel(1050, 432, Luma([255]));
    for (row, sample) in SAMPLES.iter().enumerate() {
        let baseline = row as i32 * 144 + 51;
        if let Ok(primary) = mono {
            ok &= draw(text, sample, primary, true, &mut image, baseline)?;
        }
        ok &= draw(text, sample, sans, false, &mut image, baseline + 67)?;
    }
    image.save("evidence/native.png")?;
    if let Ok(primary) = mono {
        let units = text.font_metrics(primary).units_per_em;
        for ch in "iWM0m".chars() {
            let id = text.glyph_for_char(primary, ch).unwrap();
            let em = text.advance(primary, id)?.width / units as f32;
            println!("advance {ch} = {em:.4}em units_per_em={units}");
            ok &= (em - 0.6).abs() < 0.005;
        }
    }
    for family in [
        "Apple SD Gothic Neo",
        "Malgun Gothic",
        "맑은 고딕",
        "Segoe UI",
    ] {
        for weight in [FontWeight::NORMAL, FontWeight::MEDIUM, FontWeight::BOLD] {
            if let Ok(id) = probe(text, family, weight) {
                let glyphs = "서울출시"
                    .chars()
                    .map(|ch| text.glyph_for_char(id, ch))
                    .collect::<Vec<_>>();
                println!("candidate={family} {weight} {id:?} {glyphs:?}");
            }
        }
    }
    ensure!(ok, "Native glyph verification failed");
    println!("PASS");
    Ok(())
}
