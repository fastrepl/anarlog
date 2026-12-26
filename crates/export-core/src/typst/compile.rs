use typst::layout::{Frame, FrameItem, PagedDocument};
use unicode_script::{Script, UnicodeScript};

use super::world::TypstWorld;

pub fn compile_to_pdf(content: &str) -> Result<(Vec<u8>, bool), crate::Error> {
    let result = render(&TypstWorld::new(content.to_string()));
    typst::comemo::evict(0);
    result
}

fn render(world: &TypstWorld) -> Result<(Vec<u8>, bool), crate::Error> {
    let document: PagedDocument = typst::compile(world)
        .output
        .map_err(|errors| crate::Error::TypstCompile(format!("{:?}", errors)))?;

    let options = typst_pdf::PdfOptions::default();
    let pdf = typst_pdf::pdf(&document, &options)
        .map_err(|errors| crate::Error::TypstPdf(format!("{:?}", errors)))?;

    let missing_han = document.pages.iter().any(|page| misses_han(&page.frame));
    Ok((pdf, missing_han))
}

fn misses_han(frame: &Frame) -> bool {
    frame.items().any(|(_, item)| match item {
        FrameItem::Group(group) => misses_han(&group.frame),
        FrameItem::Text(text) => text.glyphs.iter().any(|glyph| {
            glyph.id == 0
                && text.text[glyph.range()]
                    .chars()
                    .any(|c| c.script() == Script::Han)
        }),
        _ => false,
    })
}
