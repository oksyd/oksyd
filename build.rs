use slint_build::{CompilerConfiguration, DefaultTranslationContext, EmbedResourcesKind};

fn main() -> Result<(), slint_build::CompileError> {
    let configuration = CompilerConfiguration::new()
        .embed_resources(EmbedResourcesKind::EmbedFiles)
        .with_bundled_translations("resources/translations")
        .with_default_translation_context(DefaultTranslationContext::None);

    slint_build::compile_with_config("resources/ui/app.slint", configuration)
}
