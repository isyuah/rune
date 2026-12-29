//! DirectWrite resolves custom faces on the same worker as the primary weight.
use super::async_load::{FallbackJob, PreloadedFont};
use super::{blobs, css_or_named, direct_write, windows_fast_path};
use crate::fonts::{FontState, aliases, css::FontFamilyName};
use rune_core::tok::{Family, TextStyle};
use rune_text_types::{Span, SpanFamily, SpanStyle};

pub(super) fn preload(name: &str, weight: i32, italic: bool) -> Vec<PreloadedFont> {
    let Some((path, _)) = direct_write::matching_face(name, weight, italic) else {
        return Vec::new();
    };
    // OS families are registered in full. A TTC is registered once for all its indices.
    if path.starts_with(windows_fast_path::fonts_dir()) {
        return Vec::new();
    }
    blobs::preload_paths([path])
}

impl FontState {
    #[doc(hidden)]
    pub fn request_installed_styles(
        &mut self,
        slot: (&str, &str),
        style: TextStyle,
        spans: &[Span],
        families: &[SpanStyle],
    ) {
        if !self.allows_system_fonts() { return; }
        let base = match style.family {
            Family::Sans => slot.0,
            Family::Mono | Family::SystemMono => slot.1,
            Family::Named(list) => list,
        };
        self.request_style(slot, base, style.weight, style.italic);
        for span in spans {
            let list = if span.mono { slot.1 } else { base };
            self.request_style(slot, list, span.weight.unwrap_or(style.weight), style.italic || span.italic);
        }
        for run in families {
            let list = match run.span_family() {
                Some(SpanFamily::Named(name)) => name.as_str(),
                Some(SpanFamily::Mono | SpanFamily::SystemMono) => slot.1,
                Some(SpanFamily::Sans) => slot.0,
                None => continue,
            };
            self.request_style(slot, list, style.weight, style.italic);
            let range = run.range();
            for span in spans {
                if (span.start as usize) < range.end && (span.end as usize) > range.start {
                    self.request_style(slot, list, span.weight.unwrap_or(style.weight), style.italic || span.italic);
                }
            }
        }
    }

    fn request_style(&mut self, slot: (&str, &str), list: &str, weight: f32, italic: bool) {
        let weight = weight.round().clamp(1., 1000.) as i32;
        let key = (weight, italic);
        if key == (400, false) || self.requested_styles.get(list).is_some_and(|seen| seen.contains(&key)) {
            return;
        }
        self.load_installed(slot, list);
        let background = self.ensure_async_enabled();
        for family in css_or_named(list) {
            let FontFamilyName::Named(name) = family else { continue };
            if !aliases::with_lowercase(&name, |lower| self.installed.contains(lower)) { continue; }
            if background {
                let job = FallbackJob::InstalledStyle { name: name.into_owned(), weight, italic };
                if !self.fallbacks.async_load.enqueue_with_unresolved(job, true) { return; }
            } else {
                let entries = preload(&name, weight, italic);
                let before = self.font_files.len();
                self.load_preloaded_fonts(entries);
                if self.font_files.len() > before { self.invalidate_for_system_fallback(); }
            }
        }
        if self.requested_styles.len() >= 512 { self.requested_styles.clear(); }
        self.requested_styles.entry(list.to_owned()).or_default().insert(key);
    }
}
