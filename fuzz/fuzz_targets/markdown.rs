#![no_main]

use libfuzzer_sys::fuzz_target;

// Markdown rendering, with the exact options m6-md uses.
//
// m6-md and the `markdown` template filter render Markdown through comrak, so
// the parser under test is comrak's `markdown_to_html` with these extensions.
fuzz_target!(|data: &[u8]| {
    let src = String::from_utf8_lossy(data);
    let mut opts = comrak::Options::default();
    opts.extension.strikethrough = true;
    opts.extension.table = true;
    opts.extension.autolink = true;
    opts.extension.tasklist = true;
    opts.extension.footnotes = true;
    opts.extension.shortcodes = true;
    opts.render.unsafe_ = true; // pass through raw HTML in source, as m6-md does
    let _ = comrak::markdown_to_html(&src, &opts);
});
