//! What a widget that lays text out keeps of it between two measures.

use crate::css::computed::{ComputedStyle, ResolveEnv};
use crate::text::{Ellipsize, FontDatabase, TextLayout, TextStyle, WrapMode};

/// How many layouts are kept besides the current one.
const OTHER_WIDTHS: usize = 7;

/// The font of a widget's text, and the layouts it had for other widths.
///
/// One layout pass measures a node at several widths in turn, and the next pass
/// at the same ones again, so that keeping only the last layout would shape a
/// text that never changes several times in every frame.
///
/// The current layout is the widget's own field: hit testing, the caret and
/// painting all read it.
pub struct Layouts {
    style: TextStyle,
    /// The width the current layout was built for; the outer `None` when there
    /// is no current one, whatever the widget holds.
    built: Option<Option<f32>>,
    /// The most recent last.
    others: Vec<(Option<f32>, TextLayout)>,
}

impl Layouts {
    /// None yet, in the initial font: a node has no computed style until it is
    /// first measured.
    #[must_use]
    pub fn new(env: &ResolveEnv) -> Self {
        Layouts {
            style: TextStyle::from_computed(&ComputedStyle::initial(env)),
            built: None,
            others: Vec::new(),
        }
    }

    /// The font of the text, as of the last [`Layouts::restyle`].
    #[must_use]
    pub fn style(&self) -> &TextStyle {
        &self.style
    }

    /// The width the current layout was built for.
    #[must_use]
    pub fn width(&self) -> Option<f32> {
        self.built.flatten()
    }

    /// Take the font from the node's computed style.
    pub fn restyle(&mut self, style: &ComputedStyle) {
        let style = TextStyle::from_computed(style);
        if style != self.style {
            self.style = style;
            self.forget();
        }
    }

    /// Something else than the text, its font or its width has changed that a
    /// layout depends on.
    pub fn forget(&mut self) {
        self.built = None;
        self.others.clear();
    }

    /// Make `current` the layout of `text` for `width`: the one it is, one it
    /// was, or else what `build` makes in the font it is given. Returns what `current` was if that
    /// is not kept, for a text that has to be wiped.
    pub fn fit(
        &mut self,
        current: &mut TextLayout,
        text: &str,
        width: Option<f32>,
        build: impl FnOnce(&TextStyle) -> TextLayout,
    ) -> Option<TextLayout> {
        if current.text() != text {
            self.forget();
        }
        // One with boxes for want of time to look for a font is not kept.
        let last = self.built.replace(width).filter(|_| !current.is_waiting());
        if last == Some(width) {
            return None;
        }
        let known = self.others.iter().position(|(at, _)| *at == width);
        let layout = match known {
            Some(index) => self.others.remove(index).1,
            None => build(&self.style),
        };
        let was = std::mem::replace(current, layout);
        let Some(last) = last else {
            return Some(was);
        };
        if self.others.len() >= OTHER_WIDTHS {
            self.others.remove(0);
        }
        self.others.push((last, was));
        None
    }
}

/// A short text that a widget draws itself, in one line and its own font.
pub struct Caption {
    text: String,
    style: TextStyle,
    layout: Option<TextLayout>,
}

impl Caption {
    /// `text`, in the initial font until the first [`Caption::restyle`].
    #[must_use]
    pub fn new(text: &str, env: &ResolveEnv) -> Self {
        Caption {
            text: text.to_owned(),
            style: TextStyle::from_computed(&ComputedStyle::initial(env)),
            layout: None,
        }
    }

    /// Show `text` from now on.
    pub fn set(&mut self, text: &str) {
        if self.text != text {
            text.clone_into(&mut self.text);
            self.layout = None;
        }
    }

    /// Take the font from the widget's computed style.
    pub fn restyle(&mut self, style: &ComputedStyle) {
        let style = TextStyle::from_computed(style);
        if style != self.style {
            self.style = style;
            self.layout = None;
        }
    }

    /// The text, laid out if it was not.
    pub fn layout(&mut self, fonts: &mut FontDatabase) -> &TextLayout {
        self.layout.take_if(|layout| layout.is_waiting());
        self.layout.get_or_insert_with(|| {
            TextLayout::build(
                &self.text,
                &self.style,
                fonts,
                None,
                WrapMode::None,
                Ellipsize::None,
            )
        })
    }

    /// The size of the text, and nothing if there is no text.
    pub fn size(&mut self, fonts: &mut FontDatabase) -> (f32, f32) {
        if self.text.is_empty() {
            return (0.0, 0.0);
        }
        self.layout(fonts).size()
    }
}

#[cfg(test)]
mod tests {
    use super::{Layouts, OTHER_WIDTHS};
    use crate::css::computed::ResolveEnv;
    use crate::text::{Ellipsize, FontDatabase, TextLayout, WrapMode};

    #[test]
    fn a_width_is_laid_out_once_until_something_changes() {
        let mut fonts = FontDatabase::probe_only();
        let mut layouts = Layouts::new(&ResolveEnv::default());
        let mut lay_out = |text: &str, style: &crate::text::TextStyle, width| {
            TextLayout::build(
                text,
                style,
                &mut fonts,
                width,
                WrapMode::Word,
                Ellipsize::None,
            )
        };
        let mut current = lay_out("", layouts.style(), None);
        let mut fit = |layouts: &mut Layouts, text: &str, width: Option<f32>| {
            let mut built = 0;
            layouts.fit(&mut current, text, width, |style| {
                built += 1;
                lay_out(text, style, width)
            });
            assert_eq!(current.text(), text);
            assert_eq!(layouts.width(), width);
            (built, current.size().1)
        };

        let long = "several words that wrap when there is little room";
        // The first is built even when it is of the text the widget starts with.
        assert_eq!(fit(&mut layouts, "", None).0, 1);
        let (built, one) = fit(&mut layouts, long, None);
        assert_eq!(built, 1);
        let (built, many) = fit(&mut layouts, long, Some(60.0));
        assert!(built == 1 && many > one, "{built} {many}");
        assert_eq!(fit(&mut layouts, long, Some(60.0)), (0, many));
        for _ in 0..3 {
            assert_eq!(fit(&mut layouts, long, None), (0, one));
            assert_eq!(fit(&mut layouts, long, Some(60.0)), (0, many));
        }

        // Another text has no layouts yet, and the last one none any more.
        assert_eq!(fit(&mut layouts, "other", Some(60.0)).0, 1);
        assert_eq!(fit(&mut layouts, long, None).0, 1);
        assert_eq!(fit(&mut layouts, long, Some(60.0)).0, 1);
        layouts.forget();
        assert_eq!(fit(&mut layouts, long, Some(60.0)).0, 1);
        assert_eq!(fit(&mut layouts, long, None).0, 1);

        // They do not pile up.
        for width in 0..100u8 {
            let _ = fit(&mut layouts, long, Some(100.0 + f32::from(width)));
        }
        assert_eq!(layouts.others.len(), OTHER_WIDTHS);
    }
}
