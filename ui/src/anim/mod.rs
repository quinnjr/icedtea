//! Transitions, `@keyframes` animations, and the clock that drives them.
//!
//! The engine is deliberately property-agnostic: it never knows what
//! `background-color` *is*. It knows that a [`Prop`] changed, that the
//! registry row for that `Prop` carries an interpolator, and that a
//! [`Clock`] says how far along the change is. Everything property-specific
//! lives in `css::registry` and `css::value::interpolate`.
//!
//! Output is an [`Overrides`] table layered over the computed style by
//! `ComputedStyle::with_overrides` before layout and paint. Precedence is
//! CSS's: animation over transition over the base cascade.

pub mod clock;
pub mod keyframes;
pub mod transition;

use std::time::Duration;

pub use clock::{Clock, ManualClock, MonotonicClock};

use crate::anim::keyframes::ActiveAnimation;
use crate::anim::transition::{Transition, combined_ms, transitioned_props};
use crate::css::cascade::CompiledSheet;
use crate::css::computed::ComputedStyle;
use crate::css::registry::Prop;
use crate::css::value::{AnimationName, IterationCount, Keyword, Time, TimingFunction, Value};

/// A `Duration` as milliseconds.
///
/// The engine works in `f64` milliseconds internally rather than `Duration`
/// because a negative `animation-delay`/`transition-delay` puts a start time
/// *before* the clock's epoch, which `Duration` cannot represent.
#[must_use]
pub fn millis(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

/// Per-node animation output, sorted by [`Prop`], applied over the computed
/// style.
///
/// One slot per property: a later [`set`](Self::set) of the same property
/// replaces the earlier one, which is exactly the precedence rule (animation
/// overrides transition overrides the base cascade) expressed as write order.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Overrides {
    entries: Vec<(Prop, Value)>,
}

impl Overrides {
    /// Whether nothing is being animated.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// How many longhands are being overridden this frame.
    ///
    /// Additive beyond contract §6 (deviation 7): observability for this
    /// part's own tests — nothing outside `anim` reads it.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// The overriding value for `prop`, if any.
    #[must_use]
    pub fn get(&self, prop: Prop) -> Option<&Value> {
        self.entries
            .binary_search_by_key(&prop, |(entry, _)| *entry)
            .ok()
            .map(|index| &self.entries[index].1)
    }

    /// Every override, in `Prop` order.
    pub fn iter(&self) -> impl Iterator<Item = (Prop, &Value)> {
        self.entries.iter().map(|(prop, value)| (*prop, value))
    }

    /// Set `prop`'s overriding value, replacing any earlier one.
    pub fn set(&mut self, prop: Prop, value: Value) {
        match self
            .entries
            .binary_search_by_key(&prop, |(entry, _)| *entry)
        {
            Ok(index) => self.entries[index].1 = value,
            Err(index) => self.entries.insert(index, (prop, value)),
        }
    }
}

/// One `transition-*` list entry, flattened from the four longhands.
#[derive(Clone, Debug, PartialEq)]
pub struct TransitionSpec {
    /// The property this entry transitions, if it names one.
    pub prop: Option<Prop>,
    /// Whether this entry is `transition-property: all`.
    pub all: bool,
    /// `transition-duration`.
    pub duration: Time,
    /// `transition-delay`.
    pub delay: Time,
    /// `transition-timing-function`.
    pub timing: TimingFunction,
}

/// One `animation-*` list entry, flattened from the eight longhands.
#[derive(Clone, Debug, PartialEq)]
pub struct AnimationSpec {
    /// `animation-name`.
    pub name: AnimationName,
    /// `animation-duration`.
    pub duration: Time,
    /// `animation-delay`.
    pub delay: Time,
    /// `animation-timing-function`.
    pub timing: TimingFunction,
    /// `animation-iteration-count`.
    pub iterations: IterationCount,
    /// `animation-direction`: `normal`/`reverse`/`alternate`/`alternate-reverse`.
    pub direction: Keyword,
    /// `animation-fill-mode`: `none`/`forwards`/`backwards`/`both`.
    pub fill: Keyword,
    /// `animation-play-state`: `running`/`paused`.
    pub play_state: Keyword,
}

/// Interpolate two computed values of `prop` at progress `t`.
///
/// The interpolator is always the registry row's — never hand-written per
/// property here. A property with no interpolator (`animatable: None`)
/// switches discretely at `t >= 0.5`, which is what the contract asks for
/// when a non-animatable property is named explicitly in
/// `transition-property`.
#[must_use]
pub fn interpolate_prop(prop: Prop, a: &Value, b: &Value, t: f32) -> Value {
    match prop.interpolator() {
        Some(interpolate) => interpolate(a, b, t),
        None => crate::css::value::interpolate::discrete(a, b, t),
    }
}

/// Everything animating on one node.
///
/// Fed by [`restyle`](AnimationState::restyle) on every style recomputation
/// and read by [`sample`](AnimationState::sample) once per frame. It holds no
/// clock of its own: the caller passes the time in, which is what makes the
/// whole engine testable to the millisecond.
pub struct AnimationState {
    transitions: Vec<Transition>,
    animations: Vec<ActiveAnimation>,
    /// The most recent computed style. Keyframe endpoints the `@keyframes`
    /// rule omits are taken from here.
    base: Option<ComputedStyle>,
}

impl Default for AnimationState {
    fn default() -> Self {
        Self::new()
    }
}

const OUTLINE: [Prop; 4] = [
    Prop::OutlineStyle,
    Prop::OutlineWidth,
    Prop::OutlineColor,
    Prop::OutlineOffset,
];

/// Whether nothing is painted for the outline of a node with this style.
fn has_no_outline(style: &ComputedStyle) -> bool {
    let width: f32 = style.get(Prop::OutlineWidth);
    let kind: Keyword = style.get(Prop::OutlineStyle);
    width <= 0.0 || kind == Keyword::None
}

impl AnimationState {
    /// Nothing running.
    #[must_use]
    pub fn new() -> AnimationState {
        AnimationState {
            transitions: Vec::new(),
            animations: Vec::new(),
            base: None,
        }
    }

    /// How many transitions are currently running.
    ///
    /// Observability for this part's own tests (deviation 7); nothing outside
    /// `anim` reads it.
    #[must_use]
    pub fn transition_count(&self) -> usize {
        self.transitions.len()
    }

    /// How many `@keyframes` animations are currently bound.
    ///
    /// Observability for this part's own tests (deviation 7); nothing outside
    /// `anim` reads it.
    #[must_use]
    pub fn animation_count(&self) -> usize {
        self.animations.len()
    }

    /// Be at the end of every transition. Animations go on.
    pub fn end_transitions(&mut self) {
        self.transitions.clear();
    }

    /// Take a new computed style.
    ///
    /// `old` is the style this node had before the change; `None` means this
    /// is the node's first style, which is not a change and therefore starts
    /// no transitions (CSS Transitions: there is no before-change style).
    ///
    /// `sheet` carries the `@keyframes` rules `animation-name` binds to.
    pub fn restyle(
        &mut self,
        old: Option<&ComputedStyle>,
        new: &ComputedStyle,
        now: Duration,
        sheet: &CompiledSheet,
    ) {
        let now_ms = millis(now);
        self.update_transitions(old, new, now_ms);
        self.update_animations(new, now_ms, sheet);
        self.base = Some(new.clone());
    }

    /// Bind `animation-name` to the sheet's `@keyframes`, keeping animations
    /// that survive the restyle running rather than rewinding them.
    fn update_animations(&mut self, new: &ComputedStyle, now_ms: f64, sheet: &CompiledSheet) {
        let specs = new.animation_specs();
        let mut kept: Vec<ActiveAnimation> = Vec::with_capacity(specs.len());
        for spec in specs {
            let AnimationName::Named(name) = spec.name.clone() else {
                continue;
            };
            let Some(keyframes) = sheet.keyframes(&name).cloned() else {
                tracing::debug!(%name, "animation-name has no matching @keyframes rule");
                continue;
            };
            let mut animation = match self.animations.iter().position(|a| a.name == name) {
                Some(index) => {
                    let mut existing = self.animations.remove(index);
                    existing.rebind(spec, keyframes);
                    existing
                }
                None => ActiveAnimation::start(spec, name, keyframes, now_ms),
            };
            animation.apply_play_state(now_ms);
            kept.push(animation);
        }
        self.animations = kept;
    }

    /// CSS Transitions §3.1, applied to every longhand the new style says it
    /// transitions.
    fn update_transitions(
        &mut self,
        old: Option<&ComputedStyle>,
        new: &ComputedStyle,
        now_ms: f64,
    ) {
        let Some(old) = old else {
            self.transitions.clear();
            return;
        };
        let governed = transitioned_props(&new.transition_specs());

        // A property that dropped out of `transition-property` stops
        // transitioning immediately -- it is not left to finish.
        self.transitions.retain(|running| {
            governed
                .binary_search_by_key(&running.prop, |(p, _)| *p)
                .is_ok()
        });

        // An outline that is not there still has a colour, which goes along with the text's. Adwaita
        // has it take 300 ms on every row and label, in each of which the window would be painted
        // again and again with nothing in it that moves.
        let is_unseen = has_no_outline(old)
            && has_no_outline(new)
            && !self.transitions.iter().any(|it| OUTLINE.contains(&it.prop));

        for (prop, spec) in &governed {
            if is_unseen && OUTLINE.contains(prop) {
                continue;
            }
            let after = new.raw(*prop);
            let Some(index) = self.transitions.iter().position(|t| t.prop == *prop) else {
                // No transition running: start one if the value changed, and it takes any time
                // (§3.1 step 1). One of no length would still have the old value in a frame of
                // a moment before, which is what a frame is: its time is read before the
                // restyle's. `all 0s` is the initial value, so that is every node.
                if combined_ms(spec) > 0.0 && old.raw(*prop) != after {
                    self.transitions.push(Transition::start(
                        *prop,
                        old.raw(*prop).clone(),
                        after.clone(),
                        spec,
                        now_ms,
                    ));
                }
                continue;
            };

            if &self.transitions[index].to == after {
                // Already heading there: leave it alone (§3.1's "do nothing").
                continue;
            }
            let current = self.transitions[index].value_at(now_ms);
            if &current == after || combined_ms(spec) <= 0.0 {
                // Already there, or to be at once: cancel (§3.1 steps 2 and 3).
                self.transitions.remove(index);
            } else if &self.transitions[index].reversing_adjusted_start == after {
                // Going back where it came from: shorten proportionally
                // (§3.1 step 3) so an interrupted hover-out returns in the
                // time it had actually spent leaving.
                let reversed = self.transitions[index].reverse(after.clone(), spec, now_ms);
                self.transitions[index] = reversed;
            } else {
                // Anything else: retarget from the value on screen right now.
                self.transitions[index] =
                    Transition::start(*prop, current, after.clone(), spec, now_ms);
            }
        }
        self.transitions.sort_by_key(|t| t.prop);
    }

    /// Every animated value for this frame.
    ///
    /// Transitions are written first and animations second, so an animation
    /// wins on a property both touch — CSS's precedence, expressed as write
    /// order rather than as a conditional.
    pub fn sample(&mut self, now: Duration) -> Overrides {
        let now_ms = millis(now);
        // A finished transition's end value *is* the computed style's value,
        // so keeping it would override the style with itself.
        self.transitions.retain(|t| !t.is_finished(now_ms));

        let mut out = Overrides::default();
        for transition in &self.transitions {
            out.set(transition.prop, transition.value_at(now_ms));
        }
        if let Some(base) = &self.base {
            for animation in &self.animations {
                animation.sample(now_ms, base, &mut out);
            }
        }
        out
    }

    /// Whether another frame is needed.
    #[must_use]
    pub fn is_active(&self, now: Duration) -> bool {
        let now_ms = millis(now);
        self.transitions.iter().any(|t| !t.is_finished(now_ms))
            || self.animations.iter().any(|a| a.is_active(now_ms))
    }

    /// The earliest instant at which [`sample`](Self::sample) could return
    /// something different; `None` when nothing is running.
    ///
    /// This is a *lower bound*, not the exact instant: an interpolating
    /// transition changes continuously, so the honest answer is `now`, and a
    /// `steps()` transition's true next change is later than that. Reporting
    /// early can only make the frame pump ask for a frame it did not strictly
    /// need; reporting late would drop frames.
    #[must_use]
    pub fn next_deadline(&self, now: Duration) -> Option<Duration> {
        if !self.is_active(now) {
            return None;
        }
        let now_ms = millis(now);
        let mut deadline = f64::INFINITY;
        for transition in &self.transitions {
            if transition.is_finished(now_ms) {
                continue;
            }
            deadline = deadline.min(if now_ms < transition.start_ms {
                transition.start_ms
            } else {
                now_ms
            });
        }
        for animation in &self.animations {
            if animation.is_active(now_ms) {
                deadline = deadline.min(animation.next_change_ms(now_ms));
            }
        }
        if !deadline.is_finite() {
            return None;
        }
        // Finite is not the same as representable: a `calc()`-sized delay can
        // put the deadline decades past `Duration`'s ceiling, and the
        // infallible conversion panics there. Saturating is the honest answer
        // — the frame pump waits "forever", which is what such a deadline
        // means — and it keeps hostile numbers from aborting the process.
        Some(Duration::try_from_secs_f64(deadline.max(now_ms) / 1000.0).unwrap_or(Duration::MAX))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AnimationSpec, AnimationState, Clock, ManualClock, Overrides, TransitionSpec,
        interpolate_prop,
    };
    use crate::css::cascade::CompiledSheet;
    use crate::css::computed::{ComputedStyle, ResolveEnv};
    use crate::css::node::{Node, PseudoStates};
    use crate::css::registry::Prop;
    use crate::css::select::MatchCx;
    use crate::css::value::Value;
    use std::time::Duration;

    // Mutation check: make `set` push instead of doing a sorted
    // insert-or-replace and `overrides_are_sorted_by_prop_and_set_replaces`
    // fails on both the ordering and the length assertion.
    #[test]
    fn overrides_are_sorted_by_prop_and_set_replaces() {
        let mut o = Overrides::default();
        assert!(o.is_empty());

        o.set(Prop::Opacity, Value::Number(0.5));
        o.set(Prop::Color, Value::Number(1.0));
        o.set(Prop::Opacity, Value::Number(0.25));

        assert_eq!(o.len(), 2, "setting Opacity twice must replace, not append");
        assert_eq!(o.get(Prop::Opacity), Some(&Value::Number(0.25)));
        assert_eq!(o.get(Prop::Color), Some(&Value::Number(1.0)));
        assert_eq!(o.get(Prop::Filter), None);

        let props: Vec<Prop> = o.iter().map(|(p, _)| p).collect();
        assert_eq!(
            props,
            vec![Prop::Color, Prop::Opacity],
            "iteration order must be registry order (Color = 0 precedes Opacity = 1)"
        );
    }

    // Mutation check: make `interpolate_prop` ignore `prop.interpolator()`
    // and always call `discrete`, and the midpoint assertion returns 0.0
    // (a's value at t < 0.5) instead of 0.5.
    #[test]
    fn interpolate_prop_uses_the_registry_row_and_falls_back_to_discrete() {
        // `opacity` is animatable: a real number interpolation.
        let mid = interpolate_prop(Prop::Opacity, &Value::Number(0.0), &Value::Number(1.0), 0.5);
        assert_eq!(mid, Value::Number(0.5));

        // `font-family` is not animatable: discrete, so it flips at t >= 0.5.
        let a = Value::Number(0.0);
        let b = Value::Number(1.0);
        assert_eq!(
            interpolate_prop(Prop::FontFamily, &a, &b, 0.49),
            Value::Number(0.0)
        );
        assert_eq!(
            interpolate_prop(Prop::FontFamily, &a, &b, 0.5),
            Value::Number(1.0)
        );
        assert!(
            Prop::FontFamily.interpolator().is_none(),
            "this test's premise is that font-family has no registry interpolator"
        );
    }

    /// The computed style of a `button` inside a `window.background`, with
    /// `states` applied. Built from CSS rather than from field literals so the
    /// fixture exercises the same path the widget does.
    fn style_of(sheet: &CompiledSheet, states: PseudoStates) -> ComputedStyle {
        let window = Node::with_classes("window", &["background"]);
        let button = Node::new("button");
        window.append_child(&button);
        button.set_states(states);
        let mut cx = MatchCx::new();
        ComputedStyle::resolve_chain(sheet, &button, &ResolveEnv::default(), &mut cx)
    }

    fn number(overrides: &Overrides, prop: Prop) -> Option<f32> {
        match overrides.get(prop) {
            Some(Value::Number(v)) => Some(*v),
            Some(other) => panic!("{prop:?} sampled as {other:?}, expected a number"),
            None => None,
        }
    }

    const FADE_ON_HOVER: &str = "\
window { background-color: rgb(255 255 255); }
button { opacity: 1; color: rgb(0 0 0); transition: opacity 200ms linear; }
button:hover { opacity: 0; color: rgb(255 0 0); }
";

    // THE GATE (spec §7: "0/100/200 ms linear midpoint").
    // Mutation check: start transitions from `new` instead of `old` in
    // `update_transitions` and the 100 ms sample becomes 0.0.
    #[test]
    fn a_hover_change_transitions_from_the_old_value_to_the_new_one() {
        let sheet = CompiledSheet::compile(FADE_ON_HOVER);
        let normal = style_of(&sheet, PseudoStates::default());
        let hover = style_of(&sheet, PseudoStates::HOVER);
        assert_eq!(normal.raw(Prop::Opacity), &Value::Number(1.0));
        assert_eq!(hover.raw(Prop::Opacity), &Value::Number(0.0));

        let clock = ManualClock::new();
        let mut state = AnimationState::new();
        state.restyle(None, &normal, clock.now(), &sheet);
        assert!(
            state.sample(clock.now()).is_empty(),
            "the first style is not a change, so nothing transitions"
        );

        state.restyle(Some(&normal), &hover, clock.now(), &sheet);
        assert_eq!(state.transition_count(), 1);

        assert_eq!(
            number(&state.sample(Duration::from_millis(0)), Prop::Opacity),
            Some(1.0)
        );
        assert_eq!(
            number(&state.sample(Duration::from_millis(100)), Prop::Opacity),
            Some(0.5)
        );
        assert!(state.is_active(Duration::from_millis(100)));

        let finished = state.sample(Duration::from_millis(200));
        assert!(
            finished.is_empty(),
            "at the end the transition is dropped: the computed style already \
             carries the new value, so an override would be redundant"
        );
        assert!(!state.is_active(Duration::from_millis(200)));
        assert_eq!(state.transition_count(), 0);
    }

    /// The colour of an outline takes its time where there is one, or was, and none where there is
    /// nothing to be seen of it: no frame is painted for that.
    // Mutation checks: start it whatever is to be seen; go by only one of the two styles; go by
    // only the width; leave one that is fading be without its colour.
    #[test]
    fn an_outline_that_is_not_there_does_not_move() {
        let run = |outline: &str, hovered: &str| {
            let sheet = CompiledSheet::compile(&format!(
                "button {{ color: rgb(0 0 0); outline: {outline}; outline-color: currentcolor;
                    transition: outline 300ms linear; }}
                button:hover {{ color: rgb(255 0 0); {hovered} }}
                button:hover:active {{ color: rgb(0 255 0); }}"
            ));
            let [normal, hover, active] = [
                PseudoStates::default(),
                PseudoStates::HOVER,
                PseudoStates::HOVER | PseudoStates::ACTIVE,
            ]
            .map(|states| style_of(&sheet, states));
            let mut state = AnimationState::new();
            state.restyle(None, &normal, Duration::ZERO, &sheet);
            state.restyle(Some(&normal), &hover, Duration::ZERO, &sheet);
            let half = Duration::from_millis(150);
            let first = (state.is_active(half), state.sample(half));
            state.restyle(Some(&hover), &active, half, &sheet);
            let end = Duration::from_millis(400);
            (first, state.is_active(end))
        };
        for none in ["0 solid", "2px none"] {
            let ((moves, sampled), later) = run(none, "");
            assert!(!moves && sampled.is_empty() && !later, "{none}");
        }
        for (outline, hovered) in [
            ("2px solid", ""),
            ("2px solid", "outline-width: 0;"),
            ("0 solid", "outline-width: 2px;"),
        ] {
            let ((moves, sampled), later) = run(outline, hovered);
            assert!(moves && later, "{outline} {hovered}");
            assert!(sampled.get(Prop::OutlineColor).is_some(), "{outline}");
        }
    }

    // Mutation check: expand every spec as `all` and `color` -- which changes
    // on hover but is not in `transition-property` -- starts appearing in the
    // overrides.
    #[test]
    fn a_property_the_style_does_not_transition_is_never_overridden() {
        let sheet = CompiledSheet::compile(FADE_ON_HOVER);
        let normal = style_of(&sheet, PseudoStates::default());
        let hover = style_of(&sheet, PseudoStates::HOVER);
        let mut state = AnimationState::new();
        state.restyle(None, &normal, Duration::ZERO, &sheet);
        state.restyle(Some(&normal), &hover, Duration::ZERO, &sheet);
        let sampled = state.sample(Duration::from_millis(100));
        assert!(sampled.get(Prop::Color).is_none());
        assert!(sampled.get(Prop::Opacity).is_some());
    }

    // Mutation check: return `Some(now)` unconditionally from `next_deadline`
    // and the idle case stops returning None, so the frame pump never stops.
    #[test]
    fn next_deadline_is_none_only_when_nothing_is_running() {
        let sheet = CompiledSheet::compile(FADE_ON_HOVER);
        let normal = style_of(&sheet, PseudoStates::default());
        let hover = style_of(&sheet, PseudoStates::HOVER);
        let mut state = AnimationState::new();
        state.restyle(None, &normal, Duration::ZERO, &sheet);
        assert_eq!(state.next_deadline(Duration::ZERO), None);

        state.restyle(Some(&normal), &hover, Duration::ZERO, &sheet);
        assert_eq!(
            state.next_deadline(Duration::from_millis(100)),
            Some(Duration::from_millis(100)),
            "a continuously interpolating transition changes on the very next \
             frame, so the deadline is now"
        );
        let _ = state.sample(Duration::from_millis(200));
        assert_eq!(state.next_deadline(Duration::from_millis(200)), None);
    }

    // Mutation check: sample animations before transitions and the 100 ms
    // reading becomes the transition's 0.5.
    #[test]
    fn an_animation_overrides_a_transition_on_the_same_property() {
        let css = "\
@keyframes fade { from { opacity: 0; } to { opacity: 1; } }
window { background-color: rgb(255 255 255); }
button { opacity: 1; transition: opacity 200ms linear; animation: fade 1000ms linear; }
button:hover { opacity: 0; }
";
        let sheet = CompiledSheet::compile(css);
        assert!(
            sheet.keyframes("fade").is_some(),
            "the sheet must carry @keyframes fade"
        );
        let normal = style_of(&sheet, PseudoStates::default());
        let hover = style_of(&sheet, PseudoStates::HOVER);

        let mut state = AnimationState::new();
        state.restyle(None, &normal, Duration::ZERO, &sheet);
        assert_eq!(state.animation_count(), 1);
        state.restyle(Some(&normal), &hover, Duration::ZERO, &sheet);

        let sampled = state.sample(Duration::from_millis(100));
        assert_eq!(
            number(&sampled, Prop::Opacity),
            Some(0.1),
            "0.1 is the animation's value at 100 ms of 1000 ms; 0.5 would be \
             the transition's, which the animation must override"
        );
    }

    // Mutation check: rebuild `animations` unconditionally in
    // `update_animations` and the resumed sample restarts at 0.0.
    #[test]
    fn a_restyle_that_keeps_the_animation_name_does_not_restart_it() {
        let css = "\
@keyframes fade { from { opacity: 0; } to { opacity: 1; } }
window { background-color: rgb(255 255 255); }
button { opacity: 1; animation: fade 1000ms linear; }
button:hover { color: rgb(255 0 0); }
";
        let sheet = CompiledSheet::compile(css);
        let normal = style_of(&sheet, PseudoStates::default());
        let hover = style_of(&sheet, PseudoStates::HOVER);
        let mut state = AnimationState::new();
        state.restyle(None, &normal, Duration::ZERO, &sheet);
        state.restyle(Some(&normal), &hover, Duration::from_millis(500), &sheet);
        assert_eq!(
            number(&state.sample(Duration::from_millis(500)), Prop::Opacity),
            Some(0.5)
        );
    }

    // Mutation check: keep animations whose name is gone from the new style
    // and the second sample still reports the animation's value.
    #[test]
    fn dropping_animation_name_stops_the_animation() {
        let css = "\
@keyframes fade { from { opacity: 0; } to { opacity: 1; } }
window { background-color: rgb(255 255 255); }
button { opacity: 1; animation: fade 1000ms linear; }
button:hover { animation-name: none; }
";
        let sheet = CompiledSheet::compile(css);
        let normal = style_of(&sheet, PseudoStates::default());
        let hover = style_of(&sheet, PseudoStates::HOVER);
        let mut state = AnimationState::new();
        state.restyle(None, &normal, Duration::ZERO, &sheet);
        assert_eq!(state.animation_count(), 1);
        state.restyle(Some(&normal), &hover, Duration::from_millis(100), &sheet);
        assert_eq!(state.animation_count(), 0);
        assert!(state.sample(Duration::from_millis(200)).is_empty());
    }

    /// `transition: all 0s` is the initial value. A frame reads its time before it restyles, so
    /// what began then would have the old value in it.
    // Mutation checks: start one of no length; let one that runs go on to a new end when it is to
    // take no time any more.
    #[test]
    fn a_change_that_takes_no_time_is_there_at_once() {
        let css = "\
window { background-color: rgb(255 255 255); }
button { opacity: 1; }
button:hover { opacity: 0.5; transition: opacity 200ms linear; }
button:active { opacity: 0; transition: opacity 0s linear; }
";
        let sheet = CompiledSheet::compile(css);
        let normal = style_of(&sheet, PseudoStates::default());
        let hover = style_of(&sheet, PseudoStates::HOVER);
        let active = style_of(&sheet, PseudoStates::ACTIVE);
        let at = Duration::from_millis;
        let mut state = AnimationState::new();
        state.restyle(None, &hover, at(0), &sheet);
        state.restyle(Some(&hover), &normal, at(100), &sheet);
        assert!(state.sample(at(99)).is_empty());
        assert!(!state.is_active(at(99)));

        state.restyle(Some(&normal), &hover, at(200), &sheet);
        assert_eq!(number(&state.sample(at(300)), Prop::Opacity), Some(0.75));
        state.restyle(Some(&hover), &active, at(301), &sheet);
        assert!(state.sample(at(300)).is_empty());
    }

    // Mutation check: start interpolating at the style change instead of at
    // `start_ms` and the 50 ms sample becomes 0.75 rather than 1.0.
    #[test]
    fn a_transition_delay_holds_the_old_value_before_it_starts() {
        let css = "\
window { background-color: rgb(255 255 255); }
button { opacity: 1; transition: opacity 200ms linear 100ms; }
button:hover { opacity: 0; }
";
        let sheet = CompiledSheet::compile(css);
        let normal = style_of(&sheet, PseudoStates::default());
        let hover = style_of(&sheet, PseudoStates::HOVER);
        let mut state = AnimationState::new();
        state.restyle(None, &normal, Duration::ZERO, &sheet);
        state.restyle(Some(&normal), &hover, Duration::ZERO, &sheet);

        assert_eq!(
            number(&state.sample(Duration::from_millis(50)), Prop::Opacity),
            Some(1.0)
        );
        // Queried before the transition is sampled past its end: `sample`
        // permanently prunes a transition once it is finished relative to
        // the `now` it was called with (see
        // `next_deadline_is_none_only_when_nothing_is_running`), so asking
        // this after the 300 ms sample below would see an empty state and
        // trivially (and wrongly) return `None`.
        assert_eq!(
            state.next_deadline(Duration::from_millis(50)),
            Some(Duration::from_millis(100)),
            "inside the delay the next interesting instant is the start, not now"
        );
        assert_eq!(
            number(&state.sample(Duration::from_millis(200)), Prop::Opacity),
            Some(0.5)
        );
        assert!(state.sample(Duration::from_millis(300)).is_empty());
    }

    // Mutation check: clamp the delay non-negative in `delay_ms_of` and the
    // t = 0 sample becomes 1.0 instead of 0.5.
    #[test]
    fn a_negative_transition_delay_starts_part_way_through() {
        let css = "\
window { background-color: rgb(255 255 255); }
button { opacity: 1; transition: opacity 200ms linear -100ms; }
button:hover { opacity: 0; }
";
        let sheet = CompiledSheet::compile(css);
        let normal = style_of(&sheet, PseudoStates::default());
        let hover = style_of(&sheet, PseudoStates::HOVER);
        let mut state = AnimationState::new();
        state.restyle(None, &normal, Duration::ZERO, &sheet);
        state.restyle(Some(&normal), &hover, Duration::ZERO, &sheet);
        assert_eq!(
            number(&state.sample(Duration::ZERO), Prop::Opacity),
            Some(0.5)
        );
        assert!(state.sample(Duration::from_millis(100)).is_empty());
    }

    // Mutation check: make `interpolate_prop` fall back to the *new* value
    // rather than to `discrete`, and the 99 ms sample flips early.
    #[test]
    fn a_non_animatable_property_named_explicitly_switches_at_the_half_way_point() {
        let css = "\
window { background-color: rgb(255 255 255); }
button { font-family: \"Alpha\"; transition: font-family 200ms linear; }
button:hover { font-family: \"Beta\"; }
";
        let sheet = CompiledSheet::compile(css);
        let normal = style_of(&sheet, PseudoStates::default());
        let hover = style_of(&sheet, PseudoStates::HOVER);
        assert_ne!(normal.raw(Prop::FontFamily), hover.raw(Prop::FontFamily));

        let mut state = AnimationState::new();
        state.restyle(None, &normal, Duration::ZERO, &sheet);
        state.restyle(Some(&normal), &hover, Duration::ZERO, &sheet);

        let early = state.sample(Duration::from_millis(99));
        assert_eq!(
            early.get(Prop::FontFamily),
            Some(normal.raw(Prop::FontFamily))
        );
        let late = state.sample(Duration::from_millis(100));
        assert_eq!(
            late.get(Prop::FontFamily),
            Some(hover.raw(Prop::FontFamily))
        );
    }

    // Mutation check: drop the `retain` that prunes transitions no longer
    // governed and the third style leaves the opacity transition running.
    #[test]
    fn a_property_leaving_transition_property_stops_transitioning_at_once() {
        let css = "\
window { background-color: rgb(255 255 255); }
button { opacity: 1; transition: opacity 200ms linear; }
button:hover { opacity: 0; }
button:active { opacity: 0.5; transition-property: none; }
";
        let sheet = CompiledSheet::compile(css);
        let normal = style_of(&sheet, PseudoStates::default());
        let hover = style_of(&sheet, PseudoStates::HOVER);
        let active = style_of(&sheet, PseudoStates::ACTIVE);
        let mut state = AnimationState::new();
        state.restyle(None, &normal, Duration::ZERO, &sheet);
        state.restyle(Some(&normal), &hover, Duration::ZERO, &sheet);
        assert_eq!(state.transition_count(), 1);
        state.restyle(Some(&hover), &active, Duration::from_millis(100), &sheet);
        assert_eq!(state.transition_count(), 0);
        assert!(state.sample(Duration::from_millis(100)).is_empty());
    }

    // Mutation check: treat every mid-flight change as a reversal and this
    // run comes back shortened (finishing at 200 ms), failing the 250 ms
    // assertion which expects it still in flight.
    #[test]
    fn retargeting_to_a_third_value_restarts_from_what_is_on_screen() {
        let css = "\
window { background-color: rgb(255 255 255); }
button { opacity: 1; transition: opacity 200ms linear; }
button:hover { opacity: 0; }
button:active { opacity: 0.25; }
";
        let sheet = CompiledSheet::compile(css);
        let normal = style_of(&sheet, PseudoStates::default());
        let hover = style_of(&sheet, PseudoStates::HOVER);
        let active = style_of(&sheet, PseudoStates::ACTIVE);
        let mut state = AnimationState::new();
        state.restyle(None, &normal, Duration::ZERO, &sheet);
        state.restyle(Some(&normal), &hover, Duration::ZERO, &sheet);
        assert_eq!(
            number(&state.sample(Duration::from_millis(100)), Prop::Opacity),
            Some(0.5)
        );

        // 0.25 is neither the running transition's end (0.0) nor its
        // reversing anchor (1.0), so this is a retarget, not a reversal.
        state.restyle(Some(&hover), &active, Duration::from_millis(100), &sheet);
        assert_eq!(state.transition_count(), 1);
        assert_eq!(
            number(&state.sample(Duration::from_millis(200)), Prop::Opacity),
            Some(0.375),
            "half way from the 0.5 on screen to 0.25, over a fresh 200 ms"
        );
        assert!(
            state.is_active(Duration::from_millis(250)),
            "a retarget runs the full duration; it is not shortened"
        );
        assert_eq!(
            number(&state.sample(Duration::from_millis(300)), Prop::Opacity),
            None
        );
    }

    // Mutation check: skip the "already heading there" check in
    // `update_transitions` and a repeated restyle to the same target restarts
    // the run, so the 150 ms sample becomes 0.25 instead of 0.25's successor
    // 0.5 -- i.e. the run visibly stretches.
    #[test]
    fn restyling_to_the_target_it_is_already_heading_for_does_not_restart_it() {
        let sheet = CompiledSheet::compile(FADE_ON_HOVER);
        let normal = style_of(&sheet, PseudoStates::default());
        let hover = style_of(&sheet, PseudoStates::HOVER);
        let mut state = AnimationState::new();
        state.restyle(None, &normal, Duration::ZERO, &sheet);
        state.restyle(Some(&normal), &hover, Duration::ZERO, &sheet);
        // A restyle that changes nothing about opacity's target.
        state.restyle(Some(&hover), &hover, Duration::from_millis(100), &sheet);
        assert_eq!(
            number(&state.sample(Duration::from_millis(150)), Prop::Opacity),
            Some(0.25),
            "still on the original 0..200 ms timeline"
        );
        assert!(state.sample(Duration::from_millis(200)).is_empty());
    }

    use crate::anim::keyframes::ActiveAnimation;
    use crate::anim::transition::Transition;
    use crate::css::value::keyframes::{Keyframe, Keyframes};
    use crate::css::value::timing::{StepPosition, Time, TimingFunction};
    use crate::css::value::{AnimationName, IterationCount, Keyword};
    use std::rc::Rc;

    /// Every time value the engine can be handed, including the ones only a
    /// `calc()` can produce.
    const HOSTILE_TIMES: &[f32] = &[
        0.0,
        -0.0,
        1e-9,
        -1e-9,
        1.0,
        -1.0,
        1e30,
        -1e30,
        f32::MAX,
        f32::MIN,
        f32::EPSILON,
        f32::INFINITY,
        f32::NEG_INFINITY,
        f32::NAN,
    ];

    const HOSTILE_PROGRESS: &[f32] = &[
        0.0,
        1.0,
        0.5,
        -1.0,
        2.0,
        1e30,
        -1e30,
        f32::INFINITY,
        f32::NEG_INFINITY,
        f32::NAN,
    ];

    const HOSTILE_CLOCKS: &[f64] = &[
        0.0,
        -1.0,
        1.0,
        1e15,
        -1e15,
        f64::MAX,
        f64::MIN,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NAN,
    ];

    fn every_timing() -> Vec<TimingFunction> {
        vec![
            TimingFunction::Linear,
            TimingFunction::EASE,
            TimingFunction::EASE_IN,
            TimingFunction::EASE_OUT,
            TimingFunction::EASE_IN_OUT,
            TimingFunction::CubicBezier(0.0, 0.0, 1.0, 1.0),
            TimingFunction::CubicBezier(0.25, 2.0, 0.75, -1.0),
            TimingFunction::CubicBezier(f32::NAN, 0.0, 1.0, f32::NAN),
            TimingFunction::Steps(1, StepPosition::JumpStart),
            TimingFunction::Steps(1, StepPosition::JumpEnd),
            TimingFunction::Steps(2, StepPosition::JumpNone),
            TimingFunction::Steps(2, StepPosition::JumpBoth),
            TimingFunction::Steps(0, StepPosition::JumpEnd),
            TimingFunction::Steps(u32::MAX, StepPosition::JumpEnd),
        ]
    }

    // Mutation check: remove the `is_finite` guard from `duration_ms_of` and
    // a NaN duration makes `progress` return NaN, which `interpolate::number`
    // turns into a NaN opacity -- the "every sample is finite" assertion
    // fails.
    #[test]
    fn no_combination_of_hostile_times_progress_and_timing_can_panic() {
        for &duration in HOSTILE_TIMES {
            for &delay in HOSTILE_TIMES {
                for timing in every_timing() {
                    let spec = TransitionSpec {
                        prop: Some(Prop::Opacity),
                        all: false,
                        duration: Time(duration),
                        delay: Time(delay),
                        timing,
                    };
                    let transition = Transition::start(
                        Prop::Opacity,
                        Value::Number(0.0),
                        Value::Number(1.0),
                        &spec,
                        0.0,
                    );
                    for &now in HOSTILE_CLOCKS {
                        let progress = transition.progress(now);
                        assert!(
                            progress.is_finite() && (0.0..=1.0).contains(&progress),
                            "progress {progress} for duration {duration} delay {delay} \
                             at {now} left 0..=1"
                        );
                        let _ = transition.eased(now);
                        let _ = transition.value_at(now);
                        let _ = transition.is_finished(now);
                        let _ = transition.reverse(Value::Number(0.5), &spec, now);
                    }
                }
            }
        }
    }

    // Mutation check: drop the NaN guard in `TimingFunction::eval`'s caller
    // and a NaN progress propagates into the sample, failing the finiteness
    // assertion below.
    //
    // Reconciliation (Task 10): a directly-fed NaN `t` is excluded here.
    // `TimingFunction::eval` is P1's frozen code (`css/value/timing.rs`),
    // which this part's contract forbids editing, and `Linear.eval(NaN)`
    // returns `NaN` verbatim by construction (`Linear => t`) -- there is no
    // "caller-side guard" in P1 to remove, so a mutant can't hide there.
    // The task's own opening note places responsibility for a raw hostile
    // input to a P1 entry point on P1's never-panic battery, not P5's; P5's
    // obligation is that a NaN progress can never *reach* `eval` through
    // this module's own API, which is what the guard added to
    // `Transition::eased`/`ActiveAnimation::sample` enforces and what the
    // other three tests in this battery exercise end-to-end. This test keeps
    // every other hostile progress value (which P1's `eval` already survives
    // without a P5-side guard).
    #[test]
    fn every_timing_function_survives_progress_outside_zero_to_one() {
        for timing in every_timing() {
            let degenerate = matches!(
                timing,
                TimingFunction::CubicBezier(x1, y1, x2, y2)
                    if !(x1.is_finite() && y1.is_finite() && x2.is_finite() && y2.is_finite())
            );
            for &t in HOSTILE_PROGRESS {
                if t.is_nan() {
                    continue;
                }
                if degenerate {
                    // A `cubic-bezier()` with non-finite control points is a
                    // value P1 parses but cannot reject at parse time
                    // without inventing a rule the CSS spec does not state
                    // (this task's opening note). `eval` can return NaN for
                    // it even at a well-formed, non-hostile `t` (e.g. 0.5),
                    // which is a gap in P1's own frozen code
                    // (`css/value/timing.rs`) this part's contract forbids
                    // editing. What P5 owns is that it can never reach an
                    // animated value through this module's own API:
                    // `Transition::eased` wraps the same call with a
                    // fallback to the always-finite linear progress, checked
                    // here instead of on the raw `eval`. `progress()`
                    // clamps `t` into `0..=1` exactly the way this hostile
                    // `t` is folded in below (duration 1000 ms, `now_ms =
                    // t * 1000.0`).
                    let spec = TransitionSpec {
                        prop: Some(Prop::Opacity),
                        all: false,
                        duration: Time(1.0),
                        delay: Time(0.0),
                        timing,
                    };
                    let transition = Transition::start(
                        Prop::Opacity,
                        Value::Number(0.0),
                        Value::Number(1.0),
                        &spec,
                        0.0,
                    );
                    let eased = transition.eased(f64::from(t) * 1000.0);
                    assert!(
                        eased.is_finite(),
                        "{timing:?}.eased() at raw t={t} returned non-finite {eased}"
                    );
                    continue;
                }
                let y = timing.eval(t);
                assert!(
                    !y.is_nan(),
                    "{timing:?}.eval({t}) returned NaN; an animated length would \
                     become NaN and poison layout"
                );
            }
        }
    }

    // Mutation check: remove the `offset.is_finite()` filter in
    // `resolve_segment` and a NaN keyframe offset makes `sort_by` see an
    // inconsistent ordering, which `total_cmp` tolerates but the bracketing
    // search does not -- the sampled value stops being finite.
    #[test]
    fn hostile_keyframe_offsets_and_iteration_counts_never_panic() {
        let base = ComputedStyle::initial(&ResolveEnv::default());
        let frames: Rc<[Keyframe]> = Rc::from(vec![
            Keyframe {
                offsets: Rc::from(&[f32::NAN, 0.0, -5.0][..]),
                declarations: Rc::from(vec![(Prop::Opacity, Value::Number(0.0))]),
                timing: None,
            },
            Keyframe {
                offsets: Rc::from(&[f32::INFINITY, 1.0, 42.0][..]),
                declarations: Rc::from(vec![(Prop::Opacity, Value::Number(1.0))]),
                timing: Some(TimingFunction::Steps(0, StepPosition::JumpEnd)),
            },
        ]);
        let keyframes = Rc::new(Keyframes {
            name: Rc::from("hostile"),
            frames,
        });

        let counts = [
            IterationCount::Infinite,
            IterationCount::Count(0.0),
            IterationCount::Count(-3.0),
            IterationCount::Count(2.5),
            IterationCount::Count(f32::NAN),
            IterationCount::Count(f32::INFINITY),
            IterationCount::Count(1e30),
        ];
        let directions = [
            Keyword::Normal,
            Keyword::Reverse,
            Keyword::Alternate,
            Keyword::AlternateReverse,
            Keyword::None,
        ];
        let fills = [
            Keyword::None,
            Keyword::Forwards,
            Keyword::Backwards,
            Keyword::Both,
            Keyword::Normal,
        ];

        for &duration in HOSTILE_TIMES {
            for &iterations in &counts {
                for &direction in &directions {
                    for &fill in &fills {
                        let spec = AnimationSpec {
                            name: AnimationName::Named(Rc::from("hostile")),
                            duration: Time(duration),
                            delay: Time(-duration),
                            timing: TimingFunction::EASE,
                            iterations,
                            direction,
                            fill,
                            play_state: Keyword::Running,
                        };
                        let animation = ActiveAnimation::start(
                            spec,
                            Rc::from("hostile"),
                            Rc::clone(&keyframes),
                            0.0,
                        );
                        for &now in HOSTILE_CLOCKS {
                            let mut out = Overrides::default();
                            animation.sample(now, &base, &mut out);
                            if let Some(Value::Number(v)) = out.get(Prop::Opacity) {
                                assert!(
                                    v.is_finite(),
                                    "sampled a non-finite opacity {v} at {now} for \
                                     duration {duration}"
                                );
                            }
                            let _ = animation.is_active(now);
                            let _ = animation.next_change_ms(now);
                            let _ = animation.phase(now);
                        }
                    }
                }
            }
        }
    }

    // Mutation check: build the deadline with `Duration::from_secs_f64`
    // without the finiteness guard and an infinite deadline panics with
    // "can not convert float seconds to Duration: value is either too big or NaN".
    #[test]
    fn next_deadline_never_panics_on_an_unreachable_deadline() {
        let css = "\
@keyframes fade { from { opacity: 0; } to { opacity: 1; } }
window { background-color: rgb(255 255 255); }
button { opacity: 1; animation: fade 1000ms linear infinite; }
";
        let sheet = CompiledSheet::compile(css);
        let normal = style_of(&sheet, PseudoStates::default());
        let mut state = AnimationState::new();
        state.restyle(None, &normal, Duration::ZERO, &sheet);
        for &now_ms in &[0u64, 1, 999, 1000, 86_400_000] {
            let now = Duration::from_millis(now_ms);
            let _ = state.next_deadline(now);
            let _ = state.is_active(now);
            let _ = state.sample(now);
        }
    }

    // The companion to the test above: a deadline that is *finite* but far
    // beyond what a `Duration` can hold. A `calc()`-sized delay (`1e30s`)
    // sails past the `is_finite` guard, so only a fallible conversion keeps
    // this from aborting the frame pump.
    //
    // Mutation check: build the deadline with `Duration::from_secs_f64`
    // instead of `try_from_secs_f64(..).unwrap_or(Duration::MAX)` and both
    // arms panic with "can not convert float seconds to Duration: value is
    // either too big or NaN".
    #[test]
    fn next_deadline_never_panics_on_a_huge_finite_deadline() {
        // (a) the transition arm: `now_ms < start_ms`, so the deadline is the
        // transition's own out-of-range start instant.
        let css = "\
window { background-color: rgb(255 255 255); }
button { opacity: 1; transition: opacity 200ms 1e30s linear; }
button:hover { opacity: 0; }
";
        let sheet = CompiledSheet::compile(css);
        let normal = style_of(&sheet, PseudoStates::default());
        let hovered = style_of(&sheet, PseudoStates::HOVER);
        let mut state = AnimationState::new();
        state.restyle(None, &normal, Duration::ZERO, &sheet);
        state.restyle(Some(&normal), &hovered, Duration::ZERO, &sheet);
        assert_eq!(
            state.transition_count(),
            1,
            "the huge delay must still start a transition, or this proves nothing"
        );
        let deadline = state.next_deadline(Duration::ZERO);
        assert_eq!(
            deadline,
            Some(Duration::MAX),
            "an out-of-range deadline saturates rather than panicking"
        );

        // (b) the animation arm: `Phase::Before`'s `start_ms + delay_ms()`.
        let css = "\
@keyframes fade { from { opacity: 0; } to { opacity: 1; } }
window { background-color: rgb(255 255 255); }
button { opacity: 1; animation: fade 1s linear 1e30s 1 normal both; }
";
        let sheet = CompiledSheet::compile(css);
        let normal = style_of(&sheet, PseudoStates::default());
        let mut state = AnimationState::new();
        state.restyle(None, &normal, Duration::ZERO, &sheet);
        assert_eq!(
            state.animation_count(),
            1,
            "the huge delay must still bind an animation, or this proves nothing"
        );
        assert_eq!(state.next_deadline(Duration::ZERO), Some(Duration::MAX));
    }

    use crate::BUNDLED_ADWAITA_LIGHT;
    use crate::css::computed::FromValue;
    use crate::css::value::color::Rgba;

    // THE GATE (spec §7: "Adwaita's button `transition` sampled at 100 ms").
    //
    // Mutation check: change `transitioned_props` so a shorthand is pushed
    // verbatim instead of expanded, and `outline-width` (which Adwaita lists
    // separately) still transitions but `outline-style` does not -- so the
    // sharper mutation is to make `transitioned_props` keep the *first* spec
    // rather than the last: the duration reverts to the shorthand's 200 ms
    // and the width at 100 ms becomes ~1.44 px, outside the window below.
    #[test]
    fn adwaitas_button_outline_transition_is_exact_at_100ms() {
        let sheet = CompiledSheet::compile(BUNDLED_ADWAITA_LIGHT);
        let normal = style_of(&sheet, PseudoStates::default());
        let focused = style_of(&sheet, PseudoStates::FOCUS);

        // The theme's declared start and end values.
        assert_eq!(f32::from_value(normal.raw(Prop::OutlineWidth)), 0.0);
        assert_eq!(f32::from_value(focused.raw(Prop::OutlineWidth)), 2.0);
        assert_eq!(f32::from_value(normal.raw(Prop::OutlineOffset)), 4.0);
        assert_eq!(f32::from_value(focused.raw(Prop::OutlineOffset)), -2.0);

        let mut state = AnimationState::new();
        state.restyle(None, &normal, Duration::ZERO, &sheet);
        state.restyle(Some(&normal), &focused, Duration::ZERO, &sheet);

        let sampled = state.sample(Duration::from_millis(100));

        // 2 px * cubic-bezier(0.25, 0.46, 0.45, 0.94) at x = 1/3 (= 0.5790).
        let width = f32::from_value(
            sampled
                .get(Prop::OutlineWidth)
                .expect("outline-width is one of Adwaita's transitioned properties"),
        );
        assert!(
            (1.10..1.21).contains(&width),
            "outline-width at 100 ms of Adwaita's 300 ms outline transition is \
             1.158 px, got {width}"
        );

        // 4 px + (-6 px) * 0.5790 = 0.526 px.
        let offset = f32::from_value(
            sampled
                .get(Prop::OutlineOffset)
                .expect("outline-offset is transitioned"),
        );
        assert!(
            (0.45..0.62).contains(&offset),
            "outline-offset at 100 ms is 0.526 px, got {offset}"
        );

        // transparent -> rgba(53, 132, 228, 0.5), premultiplied (GTK's rule).
        let color = Rgba::from_value(
            sampled
                .get(Prop::OutlineColor)
                .expect("outline-color is transitioned"),
        );
        assert!(
            (0.27..0.31).contains(&color.a),
            "alpha at 100 ms is 0.5 * 0.5790 = 0.2895, got {}",
            color.a
        );
        assert!(
            (color.r - 53.0 / 255.0).abs() < 0.02
                && (color.g - 132.0 / 255.0).abs() < 0.02
                && (color.b - 228.0 / 255.0).abs() < 0.02,
            "premultiplied interpolation keeps the accent hue at every alpha; \
             got {color:?}, and an unpremultiplied lerp from transparent black \
             would have given r = 0.120"
        );

        // Adwaita does not transition its background, so hovering paints
        // instantly even though `transition: all` appears earlier in the rule.
        assert!(
            sampled.get(Prop::BackgroundImage).is_none(),
            "background-image is not in Adwaita's transition-property list"
        );

        assert!(state.is_active(Duration::from_millis(299)));
        assert!(state.sample(Duration::from_millis(300)).is_empty());
    }

    // Mutation check: make `update_animations` skip specs whose iteration
    // count is Infinite (an easy "guard against runaway work" mistake) and
    // `animation_count` reports 0 -- the spinner would never spin.
    #[test]
    fn adwaitas_spinner_binds_its_infinite_keyframes_animation() {
        let sheet = CompiledSheet::compile(BUNDLED_ADWAITA_LIGHT);
        assert!(
            sheet.keyframes("spin").is_some(),
            "Adwaita declares `@keyframes spin`"
        );

        let window = Node::with_classes("window", &["background"]);
        let spinner = Node::new("spinner");
        window.append_child(&spinner);
        spinner.set_state(PseudoStates::CHECKED, true);
        let mut cx = MatchCx::new();
        let style = ComputedStyle::resolve_chain(&sheet, &spinner, &ResolveEnv::default(), &mut cx);

        let mut state = AnimationState::new();
        state.restyle(None, &style, Duration::ZERO, &sheet);
        assert_eq!(state.animation_count(), 1);

        let sampled = state.sample(Duration::from_millis(250));
        assert!(
            sampled.get(Prop::Transform).is_some(),
            "`@keyframes spin` animates `transform`, so a quarter of the way \
             through its 1 s iteration the transform must be overridden"
        );
        assert!(
            state.is_active(Duration::from_secs(600)),
            "`infinite` means the spinner still asks for frames ten minutes in"
        );
    }
}
