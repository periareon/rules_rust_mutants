use proc_macro::TokenStream;
use proc_macro_shared_dep_shared::label;

#[proc_macro]
pub fn generate_shared_label(_input: TokenStream) -> TokenStream {
    format!(
        r#"
pub fn generated_shared_label() -> &'static str {{
    "{}"
}}
"#,
        label()
    )
    .parse()
    .expect("generated proc-macro output should parse")
}
