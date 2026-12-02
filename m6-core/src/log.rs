//! Logging for every service, over the `m6-log` crate.
//!
//! `m6-log` owns the Sink, the JSON line format, the macros and the log
//! heartbeat. This module re-exports them as `m6_core::log`, reads the `[log]`
//! level from `site.toml` and the service config, and adds [`watch`], the one
//! piece that needs the reactor.
//!
//! Resolution order is fixed and shared: `site.toml`'s `[log]`, then the
//! service config's `[log]`, then `--log-level`. The level is read once, at
//! start, and a change takes a restart.
//!
//! **One stream.**
//! Every line goes to stdout, which journals under systemd. There is no second
//! file to rotate, because the journal rotates.

use std::io;
use std::path::Path;

pub use m6_log::pulse;
pub use m6_log::{
    debug, error, flush, info, init, set_limits, stop, tick, trace, warn, with_operational, Level,
    Line, LogLimits, LogPulse, Sink, Type,
};

/// Watch stdout for writability under `token` while the operational Sink holds
/// bytes a full destination would not take.
///
/// A service's loop calls this after the events of one turn are handled, before
/// it waits again. The Sink never blocks: a full stdout keeps the bytes and
/// [`Sink::wants_write`] answers true, which registers the descriptor here.
/// Edge-triggered readiness reports it once per change, and the loop's `LOG`
/// arm calls [`flush`], which writes until the destination is empty or would
/// block again. Once drained, this removes the descriptor from the reactor.
pub fn watch(
    registry: &crate::platform::Registry,
    token: crate::platform::Token,
) -> io::Result<()> {
    let wants = m6_log::stdout_wants_write();
    let watched = STDOUT_WATCHED.with(|w| w.get());
    if wants && !watched {
        let Some(fd) = m6_log::stdout_fd() else {
            return Ok(());
        };
        registry.register_fd(fd, token, crate::platform::Interest::WRITABLE)?;
        STDOUT_WATCHED.with(|w| w.set(true));
    } else if !wants && watched {
        if let Some(fd) = m6_log::stdout_fd() {
            registry.deregister_fd(fd)?;
        }
        STDOUT_WATCHED.with(|w| w.set(false));
    }
    Ok(())
}

thread_local! {
    /// Whether the operational Sink's descriptor is registered with this
    /// thread's reactor. One loop thread owns one reactor and one Sink.
    static STDOUT_WATCHED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

// ── Reading a log file's tail ───────────────────────────────────────────────

/// Append the last `max_bytes` of a plain or gzip file to `out`.
///
/// A plain file is read from a seek, so only the tail is read.
/// A gzip file cannot seek and is decoded from the start.
/// A gzip file that is cut short yields what decoded before the cut.
fn append_tail(path: &Path, max_bytes: usize, out: &mut Vec<u8>) -> std::io::Result<()> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    if !path.extension().is_some_and(|e| e == "gz") {
        let len = file.metadata()?.len();
        let max = max_bytes as u64;
        if len > max {
            file.seek(SeekFrom::Start(len - max))?;
        }
        file.read_to_end(out)?;
        return Ok(());
    }
    let mut reader = flate2::read::GzDecoder::new(file);
    let mut kept: Vec<u8> = Vec::new();
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        let n = match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            // A gzip file cut short ends the read, it is not a failure.
            Err(_) if !kept.is_empty() => break,
            Err(e) => return Err(e),
        };
        kept.extend_from_slice(&chunk[..n]);
        if kept.len() > max_bytes * 2 {
            kept.drain(..kept.len() - max_bytes);
        }
    }
    let skip = kept.len().saturating_sub(max_bytes);
    out.extend_from_slice(&kept[skip..]);
    Ok(())
}

fn into_text(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

/// The last `max_bytes` of a plain or gzip file, as text.
///
/// A gzip file that is cut short yields what decoded before the cut.
/// A first line that starts mid-record is expected and is the caller's to skip.
pub fn read_tail(path: &Path, max_bytes: usize) -> std::io::Result<String> {
    let mut out = Vec::new();
    append_tail(path, max_bytes, &mut out)?;
    Ok(into_text(out))
}

/// What `site.toml`'s `[log]` says about this process: its level.
///
/// A read or parse failure is an error naming the file, a `level` that is
/// present and not a string is an error naming the key, and any key other than
/// `level` is an error naming the setting. An absent key keeps the default
/// `"info"`. The table itself is read by [`crate::config::LogConfig`], which
/// every service uses for the same table.
pub fn read_site_log_config(site_toml: &Path) -> anyhow::Result<String> {
    let text = std::fs::read_to_string(site_toml)
        .map_err(|e| anyhow::anyhow!("{} cannot be read: {e}", site_toml.display()))?;
    let val: toml::Value = text.parse::<toml::Value>().map_err(|e| {
        anyhow::anyhow!("{} is not valid TOML: {}", site_toml.display(), e.message())
    })?;
    let log = crate::config::LogConfig::from_toml(val.get("log"))?;
    Ok(log.level.unwrap_or_else(|| "info".to_string()))
}

/// Parse a log level string. Accepts `trace`, `debug`, `info`, `warn` (or
/// `warning`) and `error`, in any case. Anything else is an error naming the
/// value.
pub fn parse_level(s: &str) -> anyhow::Result<Level> {
    match s.to_ascii_lowercase().as_str() {
        "trace" => Ok(Level::Trace),
        "debug" => Ok(Level::Debug),
        "info" => Ok(Level::Info),
        "warn" | "warning" => Ok(Level::Warn),
        "error" => Ok(Level::Error),
        _ => Err(anyhow::anyhow!(
            "unknown log level {s:?}: use trace, debug, info, warn or error"
        )),
    }
}

// ── Cleaning a request-derived log value ─────────────────────────────────────

/// The marker a cut log value ends with, so a cut value is never mistaken for
/// a short one.
pub const TRUNCATED: &str = "...";

/// The invisible format characters (Unicode Cf) that reorder or hide text:
/// the Trojan Source bidi controls, the zero-width marks and the BOM. These
/// are the ones that deceive a reader, so they are escaped; the rest of Cf
/// (a soft hyphen, say) is rare in a request value and stays readable.
fn is_invisible_format(c: char) -> bool {
    matches!(
        c,
        '\u{061c}'                    // Arabic letter mark
            | '\u{200b}'..='\u{200f}' // zero-width space, ZWNJ, ZWJ, LRM, RLM
            | '\u{202a}'..='\u{202e}' // bidi embedding, override, isolate, pop
            | '\u{2060}'               // word joiner
            | '\u{2066}'..='\u{2069}' // bidi isolates
            | '\u{feff}'               // zero-width no-break space, the BOM
    )
}

/// Clean one request-derived value for a log field, given as text.
///
/// A `&str` is already valid UTF-8, so this delegates to
/// [`clean_log_field_bytes`]; the escaping and truncation are described there.
pub fn clean_log_field(value: &str, max_chars: usize) -> String {
    clean_log_field_bytes(value.as_bytes(), max_chars)
}

/// Clean one request-derived value for a log field, given as bytes.
///
/// The value must round-trip: every byte a client sent can be recovered from
/// the cleaned line. The standard library's [`<[u8]>::utf8_chunks`](slice::utf8_chunks) walks the
/// bytes without a lossy conversion, so a valid UTF-8 run is handled as
/// characters and an invalid byte is escaped individually instead of being
/// turned into U+FFFD.
///
/// The characters that must not reach a line raw are escaped with
/// [`char::escape_debug`], which prints them as `\n`, `\t`, `\u{1b}`,
/// `\u{202e}` and so on. The set is every control character (Unicode Cc: C0,
/// DEL, C1), the invisible format characters (the bidi controls, zero-width
/// marks and BOM, the Trojan Source set) and the backslash itself, escaped
/// as `\\`, so the literal text `\n` can never be confused with an
/// escaped newline. An invalid byte is escaped as `\xHH`, [`u8::escape_ascii`]'s
/// spelling. Every other character passes through unchanged: quotes, spaces and
/// printable non-ASCII stay readable. The JSON line writer then escapes the
/// quotes and backslashes it owns, which is a format need and is not done
/// here.
///
/// A value longer than `max_chars` characters is cut on a character boundary
/// and ends with [`TRUNCATED`], so a cut value says it was cut. The cut is
/// measured in the characters a reader sees, so an escape counts as the
/// several characters it prints and a multi-byte sequence is never split in
/// half.
///
/// No HTML escaping is done here; a page that shows these values escapes them
/// at render time.
pub fn clean_log_field_bytes(value: &[u8], max_chars: usize) -> String {
    let marker_chars = TRUNCATED.chars().count();
    let mut shown: Vec<char> = Vec::new();
    for chunk in value.utf8_chunks() {
        for c in chunk.valid().chars() {
            if c.is_control() || is_invisible_format(c) {
                shown.extend(c.escape_debug());
            } else if c == '\\' {
                shown.push('\\');
                shown.push('\\');
            } else {
                shown.push(c);
            }
            if shown.len() > max_chars {
                shown.truncate(max_chars.saturating_sub(marker_chars));
                shown.extend(TRUNCATED.chars());
                return shown.into_iter().collect();
            }
        }
        for &b in chunk.invalid() {
            for c in b.escape_ascii() {
                shown.push(c as char);
            }
            if shown.len() > max_chars {
                shown.truncate(max_chars.saturating_sub(marker_chars));
                shown.extend(TRUNCATED.chars());
                return shown.into_iter().collect();
            }
        }
    }
    shown.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_level_known() {
        assert_eq!(parse_level("debug").unwrap(), Level::Debug);
        assert_eq!(parse_level("INFO").unwrap(), Level::Info);
        assert_eq!(parse_level("WARN").unwrap(), Level::Warn);
        assert_eq!(parse_level("error").unwrap(), Level::Error);
        assert_eq!(parse_level("trace").unwrap(), Level::Trace);
        assert_eq!(parse_level("warning").unwrap(), Level::Warn);
    }

    #[test]
    fn an_unknown_level_is_refused_and_named() {
        let err = parse_level("verbose").unwrap_err().to_string();
        assert!(err.contains("unknown log level"), "{err}");
        assert!(err.contains("verbose"), "{err}");
        assert!(parse_level("").is_err());
    }

    #[test]
    fn a_site_toml_that_does_not_parse_is_an_error_for_the_log() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("site.toml");
        std::fs::write(&f, "[log").unwrap();
        assert!(read_site_log_config(&f).is_err());
    }

    #[test]
    fn a_site_toml_level_is_read() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("site.toml");
        std::fs::write(&f, "[log]\nlevel = \"warn\"\n").unwrap();
        assert_eq!(read_site_log_config(&f).unwrap(), "warn");
        std::fs::write(&f, "[site]\nname = \"example\"\n").unwrap();
        assert_eq!(read_site_log_config(&f).unwrap(), "info");
    }

    #[test]
    fn a_site_toml_format_key_is_refused_and_named() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("site.toml");
        std::fs::write(&f, "[log]\nlevel = \"warn\"\nformat = \"text\"\n").unwrap();
        let err = read_site_log_config(&f).unwrap_err().to_string();
        assert!(err.contains("unknown key [log] format"), "{err}");
        std::fs::write(&f, "[log]\nlevle = \"warn\"\n").unwrap();
        let err = read_site_log_config(&f).unwrap_err().to_string();
        assert!(err.contains("unknown key [log] levle"), "{err}");
    }

    #[test]
    fn a_site_toml_log_table_that_is_not_a_table_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("site.toml");
        std::fs::write(&f, "log = 3\n").unwrap();
        let err = read_site_log_config(&f).unwrap_err().to_string();
        assert!(err.contains("[log] must be a table"), "{err}");
    }

    #[test]
    fn a_non_string_level_is_an_error_naming_the_key() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("site.toml");
        std::fs::write(&f, "[log]\nlevel = 3\n").unwrap();
        let err = read_site_log_config(&f).unwrap_err().to_string();
        assert!(err.contains("[log] level"), "{err}");
    }

    #[test]
    fn read_tail_reads_plain_and_gzip_and_keeps_only_the_end() {
        let tmp = tempfile::tempdir().unwrap();
        let text: String = (0..1000).map(|i| format!("{i:04}\n")).collect();
        let plain = tmp.path().join("p");
        std::fs::write(&plain, &text).unwrap();
        let gz = tmp.path().join("g.gz");
        let mut enc = flate2::write::GzEncoder::new(
            std::fs::File::create(&gz).unwrap(),
            flate2::Compression::default(),
        );
        use std::io::Write;
        enc.write_all(text.as_bytes()).unwrap();
        enc.finish().unwrap();
        assert_eq!(read_tail(&plain, 1 << 20).unwrap(), text);
        assert_eq!(read_tail(&gz, 1 << 20).unwrap(), text);
        let tail = read_tail(&gz, 50).unwrap();
        assert_eq!(tail, &text[text.len() - 50..]);
        // Cut short: what decoded is kept.
        let bytes = std::fs::read(&gz).unwrap();
        std::fs::write(&gz, &bytes[..bytes.len() / 2]).unwrap();
        assert!(!read_tail(&gz, 1 << 20).unwrap().is_empty());
    }

    // ── clean_log_field ─────────────────────────────────────────────────────

    #[test]
    fn clean_log_field_escapes_control_characters_into_one_line() {
        let value = "curl/8.4.0\n        INJECTION\u{1b}[2K";
        let out = clean_log_field(value, 200);
        assert!(!out.contains('\n'), "a newline must not survive: {out:?}");
        assert!(!out.contains('\u{1b}'), "an ESC must not survive: {out:?}");
        assert!(
            out.contains("\\n"),
            "the newline is escaped as \\n, not dropped: {out:?}"
        );
        assert!(
            out.contains("\\u{1b}"),
            "the ESC is escaped as \\u{{1b}}, not dropped: {out:?}"
        );
    }

    #[test]
    fn clean_log_field_escapes_bidi_and_zero_width_format_characters() {
        // The Trojan Source set: a right-to-left override, an isolate and a
        // zero-width space must not reach a line raw, or a value could render
        // as something it is not.
        let value = "a\u{202e}b\u{2066}c\u{200b}d\u{feff}e";
        let out = clean_log_field(value, 200);
        assert!(!out.contains('\u{202e}'), "RLO must not survive: {out:?}");
        assert!(!out.contains('\u{200b}'), "ZWSP must not survive: {out:?}");
        assert!(
            out.contains("\\u{202e}"),
            "the RLO is escaped as \\u{{202e}}: {out:?}"
        );
        assert!(
            out.contains("\\u{200b}"),
            "the ZWSP is escaped as \\u{{200b}}: {out:?}"
        );
        assert!(
            out.contains("\\u{feff}"),
            "the BOM is escaped as \\u{{feff}}: {out:?}"
        );
    }

    #[test]
    fn clean_log_field_escapes_a_backslash_for_unambiguous_reversal() {
        // A literal backslash becomes \\, so the text \\n can never be
        // confused with an escaped newline.
        let value = "a\\b";
        assert_eq!(clean_log_field(value, 64), "a\\\\b");
    }

    #[test]
    fn clean_log_field_truncates_on_a_character_boundary_with_a_marker() {
        let value = "é".repeat(100);
        let out = clean_log_field(&value, 64);
        assert_eq!(out.chars().count(), 64, "cut to the cap: {out:?}");
        assert!(
            out.ends_with(TRUNCATED),
            "a cut value says it was cut: {out:?}"
        );
        assert!(
            out.trim_end_matches(TRUNCATED).chars().all(|c| c == 'é'),
            "every character before the marker survived intact: {out:?}"
        );
    }

    #[test]
    fn clean_log_field_keeps_a_quote_and_space_and_printable_unicode() {
        // A quote is the JSON writer's to escape, and printable bytes stay
        // readable: only the non-printable set and the backslash are escaped.
        let value = "a\"b c é ☃";
        assert_eq!(clean_log_field(value, 64), value);
    }

    #[test]
    fn clean_log_field_keeps_a_soft_hyphen_which_is_not_in_the_invisible_set() {
        // A soft hyphen is a format character but not a Trojan Source or
        // zero-width one, so it stays readable rather than being escaped.
        let value = "a\u{ad}b";
        assert_eq!(clean_log_field(value, 64), value);
    }

    #[test]
    fn clean_log_field_keeps_a_replacement_character() {
        // U+FFFD is an ordinary printable character, so it passes through.
        let value = "a\u{fffd}b";
        assert_eq!(clean_log_field(value, 64), value, "U+FFFD survives");
    }

    #[test]
    fn clean_log_field_leaves_a_short_value_unchanged() {
        assert_eq!(clean_log_field("alice", 64), "alice");
    }

    #[test]
    fn clean_log_field_bytes_round_trips_every_single_byte() {
        // All 256 byte values, controls and invalid UTF-8 included, must come
        // back byte-for-byte. The test-only unescape is the inverse of the
        // escape_debug and escape_ascii spellings the cleaner emits.
        let input: Vec<u8> = (0u16..=255).map(|b| b as u8).collect();
        let out = clean_log_field_bytes(&input, usize::MAX);
        assert_eq!(unescape(&out), input);
    }

    #[test]
    fn clean_log_field_bytes_round_trips_invalid_utf8() {
        let input = b"a\xffb\x80c\xc0\xafd";
        let out = clean_log_field_bytes(input, usize::MAX);
        assert_eq!(unescape(&out), input);
    }

    /// The test-only inverse of the cleaner's escaping: `\\`, `\\n`, `\\t`,
    /// `\\r`, `\\0`, `\\xHH` and `\\u{...}` all fold back to their bytes.
    fn unescape(s: &str) -> Vec<u8> {
        fn hex(c: char) -> u8 {
            c.to_digit(16).expect("a hex digit") as u8
        }
        let mut out = Vec::new();
        let mut chars = s.chars();
        while let Some(c) = chars.next() {
            if c != '\\' {
                let mut buf = [0u8; 4];
                out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
                continue;
            }
            match chars.next().expect("a backslash starts an escape") {
                '\\' => out.push(b'\\'),
                'n' => out.push(b'\n'),
                't' => out.push(b'\t'),
                'r' => out.push(b'\r'),
                '0' => out.push(0),
                'x' => out.push(hex(chars.next().unwrap()) * 16 + hex(chars.next().unwrap())),
                'u' => {
                    assert_eq!(chars.next(), Some('{'), "\\u{{...}}");
                    let mut digits = String::new();
                    for c in chars.by_ref() {
                        if c == '}' {
                            break;
                        }
                        digits.push(c);
                    }
                    let cp = u32::from_str_radix(&digits, 16).expect("a code point");
                    let c = char::from_u32(cp).expect("a scalar value");
                    let mut buf = [0u8; 4];
                    out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
                }
                other => panic!("unexpected escape \\{other}"),
            }
        }
        out
    }
}
