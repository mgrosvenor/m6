#![no_main]

use libfuzzer_sys::fuzz_target;

// Template parsing and rendering, through Tera the way m6-core builds it.
//
// m6-core and m6-html render every page through Tera, with autoescaping on
// for the same suffixes. The input is one raw template named the way a page
// template is named, rendered against a fixed context, so a panic or a hang
// in Tera's parser or renderer is found here.
fuzz_target!(|data: &[u8]| {
    let src = String::from_utf8_lossy(data);
    let mut tera = tera::Tera::default();
    tera.autoescape_on(vec![".html.tmpl", ".htm.tmpl", ".xml.tmpl"]);
    if tera.add_raw_template("page.html.tmpl", &src).is_err() {
        return;
    }
    let mut ctx = tera::Context::new();
    ctx.insert("title", "t");
    ctx.insert("items", &vec!["a", "b"]);
    let _ = tera.render("page.html.tmpl", &ctx);
});
