//! Display-safe text helpers shared by storage aggregation and UI events.

/// Preview length in Unicode scalar values, matching the legacy "前 24 字符+…" rule.
pub const PREVIEW_MAX_SCALARS: usize = 24;
/// Default cap for a privacy-safe firmware error/diagnostic line shown to users.
pub const DIAGNOSTIC_MAX_SCALARS: usize = 200;

/// Collapse whitespace runs to single ASCII spaces and truncate by Unicode
/// scalar values (never UTF-16 code units), appending `…` when truncated.
#[must_use]
pub fn make_preview(body: &str) -> String {
    let mut normalised = String::new();
    let mut pending_space = false;
    for ch in body.chars() {
        if ch.is_whitespace() {
            if !normalised.is_empty() {
                pending_space = true;
            }
        } else {
            if pending_space {
                normalised.push(' ');
                pending_space = false;
            }
            normalised.push(ch);
        }
    }

    if normalised.chars().count() <= PREVIEW_MAX_SCALARS {
        normalised
    } else {
        let mut preview: String = normalised.chars().take(PREVIEW_MAX_SCALARS).collect();
        preview.push('…');
        preview
    }
}

#[derive(Clone, Copy)]
enum FilterState {
    Normal,
    Esc,
    Csi,
    Osc,
    OscEsc,
}

#[inline]
fn is_unsafe_format_or_bidi(ch: char) -> bool {
    matches!(
        ch,
        '\u{00ad}'
            | '\u{061c}'
            | '\u{180e}'
            | '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{2069}'
            | '\u{feff}'
            | '\u{fff9}'..='\u{fffb}'
            | '\u{e0000}'..='\u{e007f}'
    )
}

/// Bound and flatten an untrusted diagnostic string for user-visible reasons.
/// Strips terminal escape sequences and unsafe invisible/bidi format controls,
/// collapses remaining control and whitespace characters to single ASCII spaces,
/// and truncates by Unicode scalar values after filtering.
#[must_use]
pub fn sanitize_diagnostic_text(input: &str, max_scalars: usize) -> String {
    let mut clean = String::new();
    let mut clean_len = 0usize;
    let mut pending_space = false;
    let mut truncated = false;
    let mut state = FilterState::Normal;

    for ch in input.chars() {
        let mut reprocess = true;
        while reprocess {
            reprocess = false;
            match state {
                FilterState::Normal => {
                    if ch == '\x1b' {
                        state = FilterState::Esc;
                    } else if ch == '\u{009b}' {
                        state = FilterState::Csi;
                    } else if ch == '\u{009d}' {
                        state = FilterState::Osc;
                    } else if is_unsafe_format_or_bidi(ch) {
                        // Drop invisible format and bidi controls silently.
                    } else if ch.is_control() || ch.is_whitespace() {
                        if !clean.is_empty() {
                            pending_space = true;
                        }
                    } else {
                        if pending_space {
                            if clean_len == max_scalars {
                                truncated = true;
                                break;
                            }
                            clean.push(' ');
                            clean_len += 1;
                            pending_space = false;
                        }
                        if clean_len == max_scalars {
                            truncated = true;
                            break;
                        }
                        clean.push(ch);
                        clean_len += 1;
                    }
                }
                FilterState::Esc => match ch {
                    '[' => state = FilterState::Csi,
                    ']' => state = FilterState::Osc,
                    '\x1b' => {}
                    '\u{009b}' => state = FilterState::Csi,
                    '\u{009d}' => state = FilterState::Osc,
                    '\x20'..='\x7e' => state = FilterState::Normal,
                    _ => {
                        state = FilterState::Normal;
                        reprocess = true;
                    }
                },
                FilterState::Csi => match ch {
                    '\x20'..='\x3f' => {}
                    '\x40'..='\x7e' => state = FilterState::Normal,
                    _ => {
                        state = FilterState::Normal;
                        reprocess = true;
                    }
                },
                FilterState::Osc => match ch {
                    '\x07' | '\u{009c}' => state = FilterState::Normal,
                    '\x1b' => state = FilterState::OscEsc,
                    '\x18' | '\x1a' | '\u{0080}'..='\u{009f}' => {
                        state = FilterState::Normal;
                        reprocess = true;
                    }
                    _ => {}
                },
                FilterState::OscEsc => match ch {
                    '\\' => state = FilterState::Normal,
                    '\x07' | '\u{009c}' => state = FilterState::Normal,
                    '\x1b' => {}
                    _ => state = FilterState::Osc,
                },
            }
        }
        if truncated {
            break;
        }
    }

    if truncated {
        clean.push('…');
    }
    clean
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn make_preview_empty_and_whitespace_only() {
        assert_eq!(make_preview(""), "");
        assert_eq!(make_preview(" \t\r\n\x0b\x0c\u{00a0}\u{3000} "), "");
    }

    #[test]
    fn make_preview_short_and_collapses_whitespace() {
        assert_eq!(make_preview("hello"), "hello");
        assert_eq!(make_preview("  \t hello \r\n\n  world \t "), "hello world");
        assert_eq!(make_preview("\u{00a0}a\x0b\x0c\u{3000}b\r\nc"), "a b c");
    }

    #[test]
    fn make_preview_unicode_scalar_boundaries() {
        let ascii_exact = "a".repeat(PREVIEW_MAX_SCALARS);
        assert_eq!(make_preview(&ascii_exact), ascii_exact);
        assert_eq!(
            make_preview(&format!("{ascii_exact}z")),
            format!("{ascii_exact}…")
        );

        let zh_exact = "中".repeat(PREVIEW_MAX_SCALARS);
        let zh_over = format!("{zh_exact}文");
        let zh_truncated = make_preview(&zh_over);
        assert_eq!(make_preview(&zh_exact), zh_exact);
        assert_eq!(zh_truncated, format!("{zh_exact}…"));
        assert_eq!(zh_truncated.chars().count(), PREVIEW_MAX_SCALARS + 1);

        // 24 emoji are 48 UTF-16 code units but still 24 Unicode scalar values.
        let emoji_exact = "😀".repeat(PREVIEW_MAX_SCALARS);
        assert_eq!(emoji_exact.encode_utf16().count(), PREVIEW_MAX_SCALARS * 2);
        assert_eq!(make_preview(&emoji_exact), emoji_exact);
        let emoji_truncated = make_preview(&format!("{emoji_exact}😀"));
        assert_eq!(emoji_truncated, format!("{emoji_exact}…"));
        assert_eq!(emoji_truncated.chars().count(), PREVIEW_MAX_SCALARS + 1);

        let prefix = format!("  {}\t\r\n{}", "你".repeat(12), "😀".repeat(11));
        let expected = format!("{} {}", "你".repeat(12), "😀".repeat(11));
        assert_eq!(make_preview(&format!("{prefix}  ")), expected);
        assert_eq!(make_preview(&format!("{prefix}!")), format!("{expected}…"));
    }

    #[test]
    fn sanitize_diagnostic_empty_whitespace_and_short() {
        assert_eq!(sanitize_diagnostic_text("", 0), "");
        assert_eq!(sanitize_diagnostic_text("", DIAGNOSTIC_MAX_SCALARS), "");
        assert_eq!(
            sanitize_diagnostic_text(" \t\r\n\x0b\x0c\u{00a0}\u{3000}\0\x7f ", 0),
            ""
        );
        assert_eq!(
            sanitize_diagnostic_text(" \t\r\n\0\x7f ", DIAGNOSTIC_MAX_SCALARS),
            ""
        );
        assert_eq!(
            sanitize_diagnostic_text("firmware timeout", DIAGNOSTIC_MAX_SCALARS),
            "firmware timeout"
        );
    }

    #[test]
    fn sanitize_diagnostic_collapses_controls_and_whitespace() {
        let sample = "\0\x07\t err \r\n\x08\x1f code \x7f\u{0085} 42 \u{009b}";
        let clean = sanitize_diagnostic_text(sample, DIAGNOSTIC_MAX_SCALARS);
        assert_eq!(clean, "err code 42");
        assert!(!clean.chars().any(char::is_control));

        let mut all_controls = String::from("a");
        for byte in (0x00u8..=0x1f).chain(0x7f..=0x9f) {
            all_controls.push(char::from(byte));
        }
        all_controls.push('b');
        let collapsed = sanitize_diagnostic_text(&all_controls, DIAGNOSTIC_MAX_SCALARS);
        assert_eq!(collapsed, "a b");
        assert!(!collapsed.chars().any(char::is_control));

        // Verify raw ESC/BEL/C1 CSI control bytes never pass through.
        let ansi = "\x1b[31mERR\x1b[0m \x1b]0;spoof\x07\u{009b}32mok";
        let ansi_out = sanitize_diagnostic_text(ansi, DIAGNOSTIC_MAX_SCALARS);
        assert!(!ansi_out.contains('\x1b'));
        assert!(!ansi_out.contains('\x07'));
        assert!(!ansi_out.contains('\u{009b}'));
        assert!(!ansi_out.chars().any(char::is_control));
        assert!(ansi_out.contains("ERR"));
        assert!(ansi_out.contains("ok"));
    }

    #[test]
    fn sanitize_diagnostic_max_scalars_and_unicode_boundaries() {
        assert_eq!(sanitize_diagnostic_text("a", 0), "…");
        assert_eq!(sanitize_diagnostic_text("a", 1), "a");
        assert_eq!(sanitize_diagnostic_text("ab", 1), "a…");

        let mixed = format!("错误\r\n{}!", "🔥".repeat(3));
        assert_eq!(sanitize_diagnostic_text(&mixed, 0), "…");
        assert_eq!(sanitize_diagnostic_text(&mixed, 1), "错…");
        assert_eq!(sanitize_diagnostic_text(&mixed, 2), "错误…");
        assert_eq!(sanitize_diagnostic_text(&mixed, 5), "错误 🔥🔥…");
        assert_eq!(sanitize_diagnostic_text(&mixed, 6), "错误 🔥🔥🔥…");
        assert_eq!(sanitize_diagnostic_text(&mixed, 7), "错误 🔥🔥🔥!");

        let exact = "x".repeat(DIAGNOSTIC_MAX_SCALARS);
        let over = format!("{exact}y");
        assert_eq!(
            sanitize_diagnostic_text(&exact, DIAGNOSTIC_MAX_SCALARS),
            exact
        );
        let bounded = sanitize_diagnostic_text(&over, DIAGNOSTIC_MAX_SCALARS);
        assert_eq!(bounded, format!("{exact}…"));
        assert_eq!(bounded.chars().count(), DIAGNOSTIC_MAX_SCALARS + 1);
    }

    #[test]
    fn sanitize_diagnostic_strips_bidi_and_invisible_format_controls() {
        let ranges = [
            0x00adu32..=0x00ad,
            0x061c..=0x061c,
            0x180e..=0x180e,
            0x200b..=0x200f,
            0x202a..=0x202e,
            0x2060..=0x2069,
            0xfeff..=0xfeff,
            0xfff9..=0xfffb,
            0xe0000..=0xe007f,
        ];
        for range in ranges {
            for code in range {
                let ch = char::from_u32(code).expect("valid Unicode scalar");
                assert_eq!(
                    sanitize_diagnostic_text(&format!("a{ch}b"), DIAGNOSTIC_MAX_SCALARS),
                    "ab",
                    "failed to strip U+{code:04X} adjacent to text"
                );
                assert_eq!(
                    sanitize_diagnostic_text(&format!("{ch}err{ch}"), DIAGNOSTIC_MAX_SCALARS),
                    "err",
                    "failed to strip leading/trailing U+{code:04X}"
                );
            }
        }

        let spoofed = "file\u{202e}txt.exe\u{202c}\u{200b}\u{feff}";
        let out = sanitize_diagnostic_text(spoofed, DIAGNOSTIC_MAX_SCALARS);
        assert_eq!(out, "filetxt.exe");
        assert!(!out.chars().any(is_unsafe_format_or_bidi));
        assert_eq!(sanitize_diagnostic_text("a\u{200b} \u{200c}b", 10), "a b");
    }

    #[test]
    fn sanitize_diagnostic_strips_ansi_csi_osc_and_c1_sequences() {
        assert_eq!(sanitize_diagnostic_text("\x1b[31mERR\x1b[0m", 100), "ERR");
        assert_eq!(
            sanitize_diagnostic_text("\x1b[1;38;2;255;0;0mhot\x1b[?25l\x1b[0 q!", 100),
            "hot!"
        );
        assert_eq!(
            sanitize_diagnostic_text("\x1b[31mERR\x1b[0m \x1b]0;spoof\x07\u{009b}32mok", 100),
            "ERR ok"
        );
        assert_eq!(
            sanitize_diagnostic_text("pre\x1b]0;spoof title\x07post", 100),
            "prepost"
        );
        assert_eq!(
            sanitize_diagnostic_text(
                "pre\x1b]8;;https://evil.example\x1b\\link\x1b]8;;\x1b\\post",
                100
            ),
            "prelinkpost"
        );
        assert_eq!(
            sanitize_diagnostic_text("pre\x1b]2;标题\u{009c}post", 100),
            "prepost"
        );
        assert_eq!(
            sanitize_diagnostic_text("\u{009b}31;1mwarn\u{009b}0m", 100),
            "warn"
        );
        assert_eq!(sanitize_diagnostic_text("a\u{009d}0;spoof\x07b", 100), "ab");
        assert_eq!(
            sanitize_diagnostic_text("a\u{009d}0;spoof\x1b\\b", 100),
            "ab"
        );
        assert_eq!(
            sanitize_diagnostic_text("a\u{009d}0;spoof\u{009c}b", 100),
            "ab"
        );
    }

    #[test]
    fn sanitize_diagnostic_handles_esc_two_byte_lone_and_truncated_sequences() {
        assert_eq!(
            sanitize_diagnostic_text("\x1bc\x1bM\x1b7ok\x1b8\x1b=", 100),
            "ok"
        );
        assert_eq!(sanitize_diagnostic_text("err\x1b", 100), "err");
        assert_eq!(sanitize_diagnostic_text("\x1b", 100), "");
        assert_eq!(sanitize_diagnostic_text("err\x1b[", 100), "err");
        assert_eq!(sanitize_diagnostic_text("err\x1b[31;4", 100), "err");
        assert_eq!(sanitize_diagnostic_text("\u{009b}31", 100), "");
        assert_eq!(sanitize_diagnostic_text("ok\x1b]0;unterminated", 100), "ok");
        assert_eq!(
            sanitize_diagnostic_text("ok\u{009d}0;unterminated", 100),
            "ok"
        );
        assert_eq!(
            sanitize_diagnostic_text("ok\x1b]0;unterminated\x1b", 100),
            "ok"
        );
        for embedded in ["\x1bcHIDDEN", "\x1b[31mHIDDEN"] {
            assert_eq!(
                sanitize_diagnostic_text(&format!("pre\x1b]0;evil{embedded}\x07post"), 100),
                "prepost"
            );
        }
        assert_eq!(
            sanitize_diagnostic_text("pre\x1b]0;evil\x1b\x1b\\visible\x07post", 100),
            "previsible post"
        );
        assert_eq!(sanitize_diagnostic_text("a\x1b\x1b[31mb", 100), "ab");
        assert_eq!(
            sanitize_diagnostic_text("a\x1b\u{009b}31mb\x1b\u{009d}0;spoof\x07c", 100),
            "abc"
        );
        assert_eq!(sanitize_diagnostic_text("a\x1b\nb", 100), "a b");
        assert_eq!(sanitize_diagnostic_text("a\x1b中b", 100), "a中b");
        assert_eq!(sanitize_diagnostic_text("a\x1b[31\n b", 100), "a b");
        assert_eq!(sanitize_diagnostic_text("a\x1b[31\u{202e}b", 100), "ab");

        let long_csi = format!("\x1b[{}mok", "1;".repeat(512));
        assert_eq!(sanitize_diagnostic_text(&long_csi, 10), "ok");
    }

    #[test]
    fn sanitize_diagnostic_preserves_normal_unicode_and_bounds_after_stripping() {
        let normal = "错误: café naïve Привет مرحبا 😀";
        assert_eq!(
            sanitize_diagnostic_text(normal, DIAGNOSTIC_MAX_SCALARS),
            normal
        );

        let payload = format!(
            "{}{}{}",
            "\x1b[38;5;196m\u{202e}\u{200b}".repeat(20),
            "超时🔥ok",
            "\x1b]0;spoof\x07\u{2066}\u{feff}".repeat(20)
        );
        assert_eq!(sanitize_diagnostic_text(&payload, 5), "超时🔥ok");
        assert_eq!(sanitize_diagnostic_text(&payload, 4), "超时🔥o…");
        assert_eq!(sanitize_diagnostic_text(&payload, 0), "…");

        let invisible_only = " \t\x1b[31m\x1b]0;spoof\x07\u{202e}\u{200b}\u{feff}\u{009b}0m ";
        assert_eq!(sanitize_diagnostic_text(invisible_only, 0), "");
        assert_eq!(sanitize_diagnostic_text(invisible_only, 10), "");

        assert_eq!(sanitize_diagnostic_text("a\x1b[31m   b", 2), "a …");
        assert_eq!(sanitize_diagnostic_text("a\x1b[31m   ", 1), "a");

        let exact = "x".repeat(DIAGNOSTIC_MAX_SCALARS);
        let padded = format!("\x1b[31m\u{202e}{exact}\x1b[0m\u{200b}");
        assert_eq!(
            sanitize_diagnostic_text(&padded, DIAGNOSTIC_MAX_SCALARS),
            exact
        );
        let padded_over = format!("\x1b[31m\u{202e}{exact}y\x1b[0m\u{200b}");
        let bounded = sanitize_diagnostic_text(&padded_over, DIAGNOSTIC_MAX_SCALARS);
        assert_eq!(bounded, format!("{exact}…"));
        assert_eq!(bounded.chars().count(), DIAGNOSTIC_MAX_SCALARS + 1);
    }
}
