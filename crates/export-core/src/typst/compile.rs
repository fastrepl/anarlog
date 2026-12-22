use super::world::TypstWorld;

pub fn compile_to_pdf(content: &str) -> Result<Vec<u8>, crate::Error> {
    let result = render(&TypstWorld::new(content.to_string()));
    typst::comemo::evict(0);
    result
}

fn render(world: &TypstWorld) -> Result<Vec<u8>, crate::Error> {
    let document = typst::compile(world)
        .output
        .map_err(|errors| crate::Error::TypstCompile(format!("{:?}", errors)))?;

    let options = typst_pdf::PdfOptions::default();
    let pdf = typst_pdf::pdf(&document, &options)
        .map_err(|errors| crate::Error::TypstPdf(format!("{:?}", errors)))?;

    Ok(pdf)
}
