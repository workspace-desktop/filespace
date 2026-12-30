//! Reads a theme by the theme contract of the Workspace desktop, which its `THEMING.md` and
//! `the-theme/contract.js` define: rules for named parts of its windows, colors with names,
//! and a part of CSS.
//!
//! [`Contract::look`] is what a theme makes of one part: its colors, gradients, borders,
//! corners and shadows. Sizes, fonts and transitions stay Filespace's own, and as in Workspace,
//! whatever can not be read is left out without breaking the rest.
use std::cell::Cell;
use std::collections::HashMap;
use std::str::FromStr;

/// How deep names and functions may lead to others, for a theme that never ends.
const DEPTH: usize = 16;

/// How much there may be to do for one theme, about in bytes to read. The themes that Workspace
/// comes with need less than a tenth of it.
const WORK: usize = 32 << 20;

/// Borders, and shadows where they are not blurred, end this close to the edge of a part, in
/// points. Text starts a little further in, and what is beside the part a little further out.
pub const EDGE: f32 = 4.0;

/// How many points of a gradient are drawn along each side. The colors between two of them are mixed.
pub const SIDE: usize = 12;

/// How many images or shadows a part may have. Each shadow is drawn in every frame.
const LAYERS: usize = 8;

/// Red, green, blue and alpha from 0 to 1, not multiplied.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rgba(pub [f32; 4]);

impl Rgba {
    pub const CLEAR: Self = Self([0.0; 4]);

    /// This color on top of another.
    pub fn over(self, below: Self) -> Self {
        let ([r, g, b, a], [br, bg, bb, ba]) = (self.0, below.0);
        let alpha = a + ba * (1.0 - a);
        let part = |top: f32, below: f32| {
            (top * a + below * ba * (1.0 - a)) / if alpha > 0.0 { alpha } else { 1.0 }
        };
        Self([part(r, br), part(g, bg), part(b, bb), alpha])
    }

    /// What to put on `below` for this color to be seen there, as near as something on top can.
    pub fn on_top_of(self, below: Self) -> Self {
        let [r, g, b, a] = self.0;
        if a >= 1.0 {
            return self;
        }
        let multiplied = |Self([r, g, b, a]): Self| [r * a, g * a, b * a, a];
        let (wanted, has) = (multiplied(Self([r, g, b, a])), multiplied(below));
        // The least that is enough to make every channel as bright, or as dark.
        let least = (0..4).map(|i| (wanted[i] - has[i]) / (1.0 - has[i]));
        let least = least.chain((0..3).map(|i| 1.0 - wanted[i] / has[i]));
        let alpha = least.fold(0.0, f32::max).min(a);
        if alpha == 0.0 {
            return Self::CLEAR;
        }
        let channel = |i: usize| ((wanted[i] - has[i] * (1.0 - alpha)) / alpha).clamp(0.0, 1.0);
        Self([channel(0), channel(1), channel(2), alpha])
    }

    /// Moved toward `other` with the alpha multiplied in, as gradients are.
    fn toward(self, other: Self, part: f32) -> Self {
        let [a, b] = [self.0[3], other.0[3]];
        let alpha = a + (b - a) * part;
        let whole = if alpha > 0.0 { alpha } else { 1.0 };
        let [x, y] = [self.0, other.0];
        let channel = |i: usize| (x[i] * a * (1.0 - part) + y[i] * b * part) / whole;
        Self([channel(0), channel(1), channel(2), alpha])
    }

    /// GTK's `shade()`: lightness and saturation multiplied.
    fn shade(self, by: f32) -> Self {
        let [r, g, b, a] = self.0;
        let (max, min) = (r.max(g).max(b), r.min(g).min(b));
        let (l, d) = ((max + min) / 2.0, max - min);
        let (mut h, mut s) = (0.0, 0.0);
        if d > 0.0 {
            s = if l <= 0.5 {
                d / (max + min)
            } else {
                d / (2.0 - max - min)
            };
            h = if max == r {
                (g - b) / d
            } else if max == g {
                2.0 + (b - r) / d
            } else {
                4.0 + (r - g) / d
            };
        }
        let (l, s) = ((l * by).clamp(0.0, 1.0), (s * by).clamp(0.0, 1.0));
        let c = s * l.min(1.0 - l);
        let channel = |n: f32| {
            let k = (n + h * 2.0).rem_euclid(12.0);
            l - c * (k - 3.0).min(9.0 - k).clamp(-1.0, 1.0)
        };
        Self([channel(0.0), channel(8.0), channel(4.0), a])
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Paint {
    Color(Rgba),
    /// Along a CSS angle in degrees. Stops are positions from 0 to 1 and the colors there.
    Gradient(f32, Vec<(f32, Rgba)>),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BoxShadow {
    pub inset: bool,
    /// To the right and down, then blur and spread, in points.
    pub x: f32,
    pub y: f32,
    pub blur: f32,
    pub spread: f32,
    pub color: Rgba,
}

pub const NO_BORDER: (f32, Rgba) = (0.0, Rgba::CLEAR);

/// What a theme makes of one part of a window.
#[derive(Clone, Debug, PartialEq)]
pub struct Look {
    /// Of text.
    pub color: Rgba,
    background: Rgba,
    /// The uppermost first.
    images: Vec<Paint>,
    /// How many times as wide as high its gradients are drawn.
    aspect: f32,
    /// The background ends at the border and does not go on below it.
    pub inside_border: bool,
    /// Width and color of the upper, right, lower and left border.
    pub border: [(f32, Rgba); 4],
    pub radius: f32,
    pub shadows: Vec<BoxShadow>,
}

impl Look {
    /// The color at a point from 0 to 1.
    pub fn at(&self, x: f32, y: f32) -> Rgba {
        let colors = self.images.iter().rev().map(|image| match image {
            Paint::Color(color) => *color,
            Paint::Gradient(degrees, stops) => {
                let (right, down) = slope(*degrees, self.aspect);
                between(stops, (x - 0.5) * right + (y - 0.5) * down + 0.5)
            }
        });
        colors.fold(self.background, |below, color| color.over(below))
    }

    /// This with a color below, for a part that nothing may be seen through.
    pub fn over(mut self, below: Rgba) -> Self {
        self.background = self.background.over(below);
        self
    }

    /// This in one color.
    pub fn plain(mut self, color: Rgba) -> Self {
        self.background = color;
        self.images.clear();
        self
    }

    /// This without its border and the light at it.
    pub fn without_edges(mut self) -> Self {
        self.border = [NO_BORDER; 4];
        self.shadows.clear();
        self
    }

    /// The one color that stands for all of it.
    pub fn flat(&self) -> Rgba {
        self.at(0.5, 0.5)
    }

    /// The border that goes all around, of which an edge may have more. None if the sides have
    /// too little in common for that.
    pub fn border_around(&self) -> (f32, Rgba) {
        let [top, right, bottom, left] = self.border;
        let has_it = |(width, color): (f32, Rgba)| width >= left.0 && color.0[3] >= left.1.0[3];
        if left == right && has_it(top) && has_it(bottom) {
            left
        } else {
            NO_BORDER
        }
    }

    /// Its colors from edge to edge: those that are drawn, and those between stops that are close together.
    pub fn colors(&self) -> impl Iterator<Item = Rgba> {
        const STEPS: usize = 2 * (SIDE - 1);
        let across = || (0..=STEPS).map(|step| step as f32 / STEPS as f32);
        let mut points = vec![(0.5, 0.5)];
        if !self.is_flat() {
            points.extend(across().flat_map(|x| across().map(move |y| (x, y))));
        }
        for image in &self.images {
            let Paint::Gradient(degrees, stops) = image else {
                continue;
            };
            let (right, down) = slope(*degrees, self.aspect);
            for ends in stops.windows(2) {
                let (from, to) = (ends[0].0, ends[1].0);
                // Two colors can meet right at a stop.
                for part in [0.001, 0.25, 0.5, 0.75, 0.999] {
                    let along = from + (to - from) * part - 0.5;
                    // The points that are this far along are on one line.
                    points.extend(across().map(|at| {
                        let on_line = |by, along_line| 0.5 + (along - (at - 0.5) * along_line) / by;
                        if down.abs() > right.abs() {
                            (at, on_line(down, right))
                        } else {
                            (on_line(right, down), at)
                        }
                    }));
                }
            }
        }
        let inside = |at: f32| (0.0..=1.0).contains(&at);
        points.retain(|(x, y)| inside(*x) && inside(*y));
        points.into_iter().map(|(x, y)| self.at(x, y))
    }

    pub fn is_flat(&self) -> bool {
        self.images.is_empty()
    }
}

/// How far a way across a part goes along a CSS angle: to the right, and down. The way from
/// corner to corner is 1.
fn slope(degrees: f32, aspect: f32) -> (f32, f32) {
    let (right, up) = degrees.to_radians().sin_cos();
    let (right, down) = (right * aspect, -up);
    let whole = right.abs() + down.abs();
    (right / whole, down / whole)
}

fn between(stops: &[(f32, Rgba)], position: f32) -> Rgba {
    let next = stops.partition_point(|(stop, _)| *stop < position);
    match stops.get(next) {
        None => stops.last().map_or(Rgba::CLEAR, |(_, color)| *color),
        Some((_, first)) if next == 0 => *first,
        Some(&(to, b)) => {
            let (from, a) = stops[next - 1];
            a.toward(b, (position - from) / (to - from).max(f32::EPSILON))
        }
    }
}

/// One item of a selector, such as `button.flat:not(:hover)`. It also describes a real part of
/// a window, with every class and state that this has.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Compound {
    widget: Option<String>,
    classes: Vec<String>,
    states: Vec<String>,
    not: Vec<Compound>,
    /// It has something that no part of Filespace has, such as an id.
    never: bool,
}

impl Compound {
    fn parse(text: &str) -> Self {
        let mut new = Self::default();
        let mut rest = text;
        while let Some(first) = rest.chars().next() {
            let sign = (!first.is_alphabetic()).then_some(first);
            if sign.is_some() {
                rest = &rest[first.len_utf8()..];
            }
            if sign == Some(':') {
                rest = rest.strip_prefix(':').unwrap_or(rest);
            }
            let end = rest
                .find(|c: char| !c.is_alphanumeric() && c != '-' && c != '_')
                .unwrap_or(rest.len());
            let (name, after) = rest.split_at(end);
            let name = name.to_owned();
            rest = after;
            match sign {
                None => new.widget = Some(name),
                Some('.') => new.classes.push(name),
                Some('*') if name.is_empty() => {}
                Some(':') => {
                    let Some(inside) = rest.strip_prefix('(') else {
                        new.states.push(name);
                        continue;
                    };
                    let (inside, _, after) = cut(inside, ")").unwrap_or((inside, ')', ""));
                    rest = after;
                    // GTK knows no `:not()` with more than one item, nor one in another.
                    let one = !inside.trim().contains(char::is_whitespace);
                    if name == "not" && one && !inside.contains(":not(") {
                        new.not
                            .extend(split(inside, ',').map(|text| Self::parse(text.trim())));
                    } else {
                        new.never = true;
                    }
                }
                Some(_) => return Self { never: true, ..new },
            }
        }
        new
    }

    fn fits(&self, part: &Self) -> bool {
        let has = |all: &[String], some: &[String]| some.iter().all(|name| all.contains(name));
        !self.never
            && (self.widget.is_none() || self.widget == part.widget)
            && has(&part.classes, &self.classes)
            && has(&part.states, &self.states)
            && !self.not.iter().any(|not| not.fits(part))
    }

    /// Classes with states, and widgets.
    fn weight(&self) -> (usize, usize) {
        let own = (
            self.classes.len() + self.states.len(),
            usize::from(self.widget.is_some()),
        );
        let not = self.not.iter().map(Self::weight);
        not.fold(own, |sum, not| (sum.0 + not.0, sum.1 + not.1))
    }
}

/// Compounds, and whether each has to be right inside of the one before.
type Selector = Vec<(bool, Compound)>;

fn selector(text: &str) -> Option<Selector> {
    let (mut found, mut child) = (Selector::new(), false);
    for text in split(&text.replace('>', " > "), ' ').filter(|text| !text.is_empty()) {
        match text {
            ">" => child = true,
            "+" | "~" => return None,
            // The body of a menu in themes from before the contract, which names the menu.
            "contents" if !found.is_empty() => child = false,
            _ => found.push((std::mem::take(&mut child), Compound::parse(text))),
        }
    }
    (!found.is_empty()).then_some(found)
}

/// Whether a selector fits a part, given with all it is in.
fn fits(selector: &[(bool, Compound)], part: &[(bool, Compound)]) -> bool {
    let (Some(((child, last), before)), Some(((_, part), around))) =
        (selector.split_last(), part.split_last())
    else {
        return false;
    };
    let deepest = around.len();
    last.fits(part)
        && (before.is_empty()
            || (if *child { deepest.max(1) } else { 1 }..=deepest)
                .any(|depth| fits(before, &around[..depth])))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Rule {
    selectors: Vec<Selector>,
    /// How long these are in the theme.
    length: usize,
    declarations: Vec<(String, String)>,
}

/// A style sheet.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Sheet {
    /// Colors and other values by name: `--name`, or `@name` for those only GTK knows.
    names: HashMap<String, String>,
    rules: Vec<Rule>,
}

impl Sheet {
    pub fn parse(css: &str) -> Self {
        let css = without_comments(css);
        let mut new = Self::default();
        let mut rest = css.trim();
        while let Some((before, stop, after)) = cut(rest, "{;") {
            let before = before.trim();
            let body = if stop == '{' {
                let (body, _, after) = cut(after, "}").unwrap_or((after, '}', ""));
                rest = after.trim();
                Some(body)
            } else {
                rest = after.trim();
                None
            };
            if let Some(color) = before.strip_prefix("@define-color") {
                if let Some((name, value)) = color.trim().split_once(char::is_whitespace) {
                    new.name(&format!("@{name}"), value);
                }
                continue;
            }
            let Some(body) = body.filter(|_| !before.starts_with('@')) else {
                continue;
            };
            let declarations = split(body, ';').filter_map(|line| line.split_once(':'));
            let declarations = declarations.map(|(name, value)| (name.trim(), value.trim()));
            if before == ":root" {
                for (name, value) in declarations.filter(|(name, _)| name.starts_with("--")) {
                    new.name(name, value);
                }
                continue;
            }
            new.rules.push(Rule {
                selectors: split(before, ',').filter_map(selector).collect(),
                length: before.len(),
                declarations: declarations
                    .map(|(name, value)| (name.to_ascii_lowercase(), value.to_owned()))
                    .collect(),
            });
        }
        new
    }

    /// Give a value a name, as `:root { --name: value; }` does. The last one counts.
    pub fn name(&mut self, name: &str, value: &str) {
        self.names.insert(key(name), value.trim().to_owned());
    }
}

/// `@theshell_accent` is the old way to write `--theshell-accent`.
fn key(name: &str) -> String {
    match name.strip_prefix("@theshell_") {
        Some(token) => format!("--theshell-{}", token.replace('_', "-")),
        None => name.to_owned(),
    }
}

/// Style sheets together. Later ones count more.
pub struct Contract<'a> {
    sheets: Vec<&'a Sheet>,
    dark: bool,
    /// What is left of [`WORK`].
    work: Cell<usize>,
}

impl<'a> Contract<'a> {
    pub fn new(sheets: Vec<&'a Sheet>, dark: bool) -> Self {
        let work = Cell::new(WORK);
        Self { sheets, dark, work }
    }

    /// Whether a theme was so much to do that something was left out.
    pub fn was_too_much(&self) -> bool {
        self.work.get() == 0
    }

    /// Do a part of the work, if there may be that much more.
    fn work(&self, part: usize) -> Option<()> {
        let left = self.work.get().saturating_sub(part);
        self.work.set(left);
        (left > 0).then_some(())
    }

    /// The color with a name such as `--theshell-accent`.
    pub fn named(&self, name: &str) -> Option<Rgba> {
        self.color(self.value(name)?, Rgba::CLEAR, DEPTH)
    }

    /// What the theme makes of a part. This is written like a selector with `>` only, from the
    /// window inward, and has every class and state of each: `window.theshell-settings > button`.
    pub fn look(&self, part: &str) -> Look {
        let aspect = super::aspect(part);
        let part = selector(part).unwrap_or_default();
        let mut look = Look {
            color: Rgba([1.0; 4]),
            background: Rgba::CLEAR,
            images: Vec::new(),
            aspect,
            inside_border: false,
            border: [NO_BORDER; 4],
            radius: 0.0,
            shadows: Vec::new(),
        };
        for depth in 1..=part.len() {
            // Text has the color of what it is in.
            let declarations = self.declarations(&part[..depth]);
            let colors = declarations.iter().filter(|(name, _)| *name == "color");
            let mut colors = colors.filter_map(|(_, value)| self.color(value, look.color, DEPTH));
            look.color = colors.next_back().unwrap_or(look.color);
            if depth == part.len() {
                let mut borders = [Border::default(); 4];
                for (name, value) in declarations {
                    self.declare(&mut look, &mut borders, name, &value);
                }
                look.border = borders.map(|border| {
                    let width = if border.shown { border.width } else { 0.0 };
                    (width, border.color.unwrap_or(look.color))
                });
                // [`Look::colors`] will look at so many points of each.
                let stops = look.images.iter().map(|image| match image {
                    Paint::Color(_) => 0,
                    Paint::Gradient(_, stops) => stops.len(),
                });
                let points = 100 * (3 + stops.sum::<usize>());
                if self.work(100 * points * look.images.len()).is_none() {
                    look.images.clear();
                }
            }
        }
        look
    }

    fn value(&self, name: &str) -> Option<&str> {
        let name = key(name);
        let mut sheets = self.sheets.iter().rev();
        sheets.find_map(|sheet| sheet.names.get(&name).map(String::as_str))
    }

    /// Names and values for a part, those that count most last, with `var()` filled in.
    fn declarations(&self, part: &[(bool, Compound)]) -> Vec<(&str, String)> {
        let mut found = Vec::new();
        for (level, sheet) in self.sheets.iter().enumerate() {
            for rule in &sheet.rules {
                // A selector such as `* * *` is tried in several ways.
                if self.work(1 + 4 * rule.length).is_none() {
                    return Vec::new();
                }
                let weights = rule.selectors.iter().filter(|s| fits(s, part)).map(|s| {
                    let weights = s.iter().map(|(_, compound)| compound.weight());
                    weights.fold((0, 0), |sum, w| (sum.0 + w.0, sum.1 + w.1))
                });
                if let Some(weight) = weights.max() {
                    found.push((level, weight, &rule.declarations));
                }
            }
        }
        found.sort_by_key(|(level, weight, _)| (*level, *weight));
        let declarations = found.into_iter().flat_map(|(_, _, all)| all);
        declarations
            .filter_map(|(name, value)| Some((name.as_str(), self.filled(value)?)))
            .collect()
    }

    /// `value` with its `var()` replaced. None if that is longer than any theme needs, which would
    /// take long to read and to draw.
    fn filled(&self, value: &str) -> Option<String> {
        let mut value = value.to_owned();
        for _ in 0..DEPTH * 4 {
            self.work(32 + value.len())?;
            if value.len() > 4096 {
                return None;
            }
            let Some(start) = value.to_ascii_lowercase().find("var(") else {
                return Some(value);
            };
            let (inside, _, after) = cut(&value[start + 4..], ")")?;
            let (name, other) = match inside.split_once(',') {
                Some((name, other)) => (name, Some(other)),
                None => (inside, None),
            };
            let new = self.value(name.trim()).or(other)?;
            value = format!("{}{new}{after}", &value[..start]);
        }
        None
    }

    fn color(&self, text: &str, current: Rgba, depth: usize) -> Option<Rgba> {
        let depth = depth.checked_sub(1)?;
        // Even a short name takes a while to be looked up.
        self.work(160)?;
        let text = self.filled(text)?;
        let text = text.trim();
        if text.eq_ignore_ascii_case("currentcolor") {
            return Some(current);
        }
        if text.starts_with('@') {
            return self.color(self.value(text)?, current, depth);
        }
        if let Some((name, inside)) = function(text) {
            let all: Vec<_> = split(inside, ',').collect();
            let color = |i: usize| self.color(all.get(i)?, current, depth);
            let number = |i: usize| number(all.get(i)?.trim());
            match name.as_str() {
                "light-dark" => return color(usize::from(self.dark)),
                "alpha" => {
                    let Rgba([r, g, b, a]) = color(0)?;
                    return Some(Rgba([r, g, b, (a * number(1)?).clamp(0.0, 1.0)]));
                }
                "shade" => return Some(color(0)?.shade(number(1)?)),
                "mix" => {
                    let (a, b, part) = (color(0)?.0, color(1)?.0, number(2)?);
                    let mix = |i: usize| (a[i] + (b[i] - a[i]) * part).clamp(0.0, 1.0);
                    return Some(Rgba([mix(0), mix(1), mix(2), mix(3)]));
                }
                _ => {}
            }
        }
        let color = svgtypes::Color::from_str(text).ok()?;
        let [r, g, b, a] = [color.red, color.green, color.blue, color.alpha];
        Some(Rgba([r, g, b, a].map(|channel| f32::from(channel) / 255.0)))
    }

    fn declare(&self, look: &mut Look, borders: &mut [Border; 4], name: &str, value: &str) {
        // It is taken apart, once for each border.
        if self.work(4 * value.len()).is_none() {
            return;
        }
        let color = |text: &str| self.color(text, look.color, DEPTH);
        let layers: Vec<_> = split(value, ',').take(LAYERS + 1).collect();
        if layers.len() > LAYERS {
            return;
        }
        let layers = layers.into_iter();
        match name {
            "background" => {
                let (mut base, mut images) = (Rgba::CLEAR, Vec::new());
                for layer in layers {
                    // Words about the size, the position and repeating have no use here.
                    let words = split(layer, ' ').filter(|word| !word.is_empty());
                    let found = words.filter_map(|word| self.background(word, look.color));
                    let found: Vec<_> = found.collect();
                    if found.is_empty() {
                        return;
                    }
                    for paint in found {
                        match paint {
                            Paint::Color(color) => base = color,
                            Paint::Gradient(..) => images.push(paint),
                        }
                    }
                }
                (look.background, look.images) = (base, images);
            }
            "background-color" => look.background = color(value).unwrap_or(look.background),
            "background-image" => {
                let images = layers.map(|image| self.background(image, look.color));
                if let Some(mut images) = images.collect::<Option<Vec<_>>>() {
                    images.retain(|image| *image != Paint::Color(Rgba::CLEAR));
                    look.images = images;
                }
            }
            "background-clip" => look.inside_border = value != "border-box",
            "border-radius" => {
                let first = value.split([' ', '/']).next().and_then(length);
                look.radius = first.unwrap_or(look.radius);
            }
            "box-shadow" => {
                let shadows = layers.map(|shadow| self.shadow(shadow, look.color));
                if value == "none" {
                    look.shadows.clear();
                } else if let Some(shadows) = shadows.collect() {
                    look.shadows = shadows;
                }
            }
            _ => {
                let Some(rest) = name.strip_prefix("border") else {
                    return;
                };
                let sides = ["-top", "-right", "-bottom", "-left"];
                let side = sides.iter().position(|side| rest.starts_with(side));
                let what = side.map_or(rest, |side| &rest[sides[side].len()..]);
                let words: Vec<_> = split(value, ' ').filter(|word| !word.is_empty()).collect();
                for (i, border) in borders.iter_mut().enumerate() {
                    if side.is_some_and(|side| side != i) {
                        continue;
                    }
                    if what.is_empty() {
                        *border = Border::default();
                        words.iter().for_each(|word| border.word(word, &color));
                    } else if matches!(what, "-color" | "-width" | "-style") {
                        // One value for all, or two or more around from the top.
                        let word = words.get(i).or(words.get(i.saturating_sub(2)));
                        if let Some(word) = word.or(words.first()) {
                            border.word(word, &color);
                        }
                    }
                }
            }
        }
    }

    /// One layer of a background.
    fn background(&self, text: &str, current: Rgba) -> Option<Paint> {
        let text = text.trim();
        let gradient = function(text).filter(|(name, _)| name.ends_with("-gradient"));
        let Some((name, inside)) = gradient else {
            let color = if text == "none" {
                Some(Rgba::CLEAR)
            } else {
                self.color(text, current, DEPTH)
            };
            return color.map(Paint::Color);
        };
        let mut parts = split(inside, ',').map(str::trim).peekable();
        let angle = parts.peek().and_then(|text| direction(text));
        let is_stop = |text: &&str| self.stop(text, current).is_some();
        if angle.is_some() || !parts.peek().is_some_and(is_stop) {
            parts.next();
        }
        let parts: Option<Vec<_>> = parts.map(|stop| self.stop(stop, current)).collect();
        let stops = placed(parts?)?;
        if name == "linear-gradient" {
            return Some(Paint::Gradient(angle.unwrap_or(180.0), stops));
        }
        // Round and repeating ones become the color in their middle.
        Some(Paint::Color(between(&stops, 0.5)))
    }

    /// A color of a gradient and where it is.
    fn stop(&self, text: &str, current: Rgba) -> Option<(Option<f32>, Rgba)> {
        let mut words = split(text, ' ').filter(|word| !word.is_empty());
        let color = self.color(words.next()?, current, DEPTH)?;
        let percent = words.next().and_then(|word| word.strip_suffix('%'));
        Some((percent.and_then(|p| Some(number(p)? / 100.0)), color))
    }

    fn shadow(&self, text: &str, current: Rgba) -> Option<BoxShadow> {
        let (mut inset, mut color, mut lengths) = (false, current, Vec::new());
        for word in split(text, ' ').filter(|word| !word.is_empty()) {
            if word == "inset" {
                inset = true;
            } else if let Some(length) = length(word) {
                lengths.push(length);
            } else {
                color = self.color(word, current, DEPTH)?;
            }
        }
        let at = |i: usize| lengths.get(i).copied();
        let blur = at(2).unwrap_or(0.0).clamp(0.0, 64.0);
        // Its edge is in the middle of the blur.
        let most = EDGE + blur / 2.0;
        Some(BoxShadow {
            inset,
            x: at(0)?.clamp(-most, most),
            y: at(1)?.clamp(-most, most),
            blur,
            spread: at(3).unwrap_or(0.0).clamp(-most, EDGE),
            color,
        })
    }
}

#[derive(Clone, Copy, Default)]
struct Border {
    width: f32,
    shown: bool,
    /// Otherwise that of the text.
    color: Option<Rgba>,
}

impl Border {
    fn word(&mut self, word: &str, color: &impl Fn(&str) -> Option<Rgba>) {
        if let Some(width) = length(word) {
            self.width = width.clamp(0.0, EDGE);
        } else if matches!(word, "none" | "hidden") {
            self.shown = false;
        } else if let Some(color) = color(word) {
            self.color = Some(color);
        } else {
            self.shown = true;
        }
    }
}

/// Stops with every position, in order.
fn placed(stops: Vec<(Option<f32>, Rgba)>) -> Option<Vec<(f32, Rgba)>> {
    let last = stops.len().checked_sub(1)?;
    let mut placed: Vec<(f32, Rgba)> = Vec::with_capacity(stops.len());
    let mut found = None;
    for (i, (position, color)) in stops.iter().enumerate() {
        let before = placed.last().map_or(0.0, |(before, _)| *before);
        let position = position.unwrap_or_else(|| {
            // Evenly up to the next one that has a position.
            let known = found.filter(|(next, _)| *next >= i);
            let mut later = (i..=last).map(|next| (next, stops[next].0));
            let (next, end) = known.unwrap_or_else(|| {
                let next = later.find_map(|(next, position)| Some((next, position?)));
                next.unwrap_or((last, 1.0))
            });
            found = Some((next, end));
            if i == 0 {
                0.0
            } else {
                before + (end - before) / (next - i + 1) as f32
            }
        });
        placed.push((position.max(before), *color));
    }
    Some(placed)
}

/// The angle that `160deg` or `to bottom` stands for.
fn direction(text: &str) -> Option<f32> {
    if let Some(sides) = text.strip_prefix("to ") {
        let has = |side: &str| sides.split_whitespace().any(|word| word == side);
        let right = f32::from(has("right")) - f32::from(has("left"));
        let up = f32::from(has("top")) - f32::from(has("bottom"));
        return Some(right.atan2(up).to_degrees());
    }
    let units = [("deg", 1.0), ("grad", 0.9), ("turn", 360.0)];
    let unit = units.iter().find(|(unit, _)| text.ends_with(unit))?;
    let degrees = number(text.strip_suffix(unit.0)?)? * unit.1;
    degrees.is_finite().then_some(degrees)
}

fn length(text: &str) -> Option<f32> {
    let number = text.strip_suffix("px");
    self::number(number.or((text == "0").then_some(text))?)
}

/// Not "nan" or "inf", which Rust would take.
fn number(text: &str) -> Option<f32> {
    text.parse().ok().filter(|number: &f32| number.is_finite())
}

/// The name in small letters and the inside of `name(inside)`.
fn function(text: &str) -> Option<(String, &str)> {
    let (name, inside) = text.strip_suffix(')')?.split_once('(')?;
    Some((name.to_ascii_lowercase(), inside))
}

/// The first of the characters in `stops` outside of strings and brackets, with the text
/// before and after it.
fn cut<'a>(text: &'a str, stops: &str) -> Option<(&'a str, char, &'a str)> {
    let (mut depth, mut string, mut escaped) = (0_usize, None, false);
    for (i, c) in text.char_indices() {
        if std::mem::take(&mut escaped) {
            continue;
        }
        match (c, string) {
            ('\\', _) => escaped = true,
            // A string ends with its line, so a forgotten quote does little harm.
            (_, Some(quote)) => string = string.filter(|_| c != quote && c != '\n'),
            _ if depth == 0 && stops.contains(c) => {
                return Some((&text[..i], c, &text[i + c.len_utf8()..]));
            }
            ('"' | '\'', None) => string = Some(c),
            ('(' | '[' | '{', None) => depth += 1,
            (')' | ']' | '}', None) => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    None
}

/// The parts between a separator outside of strings and brackets. A space stands for any.
fn split(text: &str, separator: char) -> impl Iterator<Item = &str> {
    let stops = if separator == ' ' {
        " \t\r\n\u{c}".to_owned()
    } else {
        separator.to_string()
    };
    let mut rest = Some(text);
    std::iter::from_fn(move || {
        let text = rest.take()?;
        let Some((before, _, after)) = cut(text, &stops) else {
            return Some(text);
        };
        rest = Some(after);
        Some(before)
    })
}

fn without_comments(css: &str) -> String {
    let mut out = String::with_capacity(css.len());
    let mut rest = css;
    while let Some(at) = rest.find(['/', '"', '\'', '\\']) {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        if let Some(comment) = rest.strip_prefix("/*") {
            rest = comment.split_once("*/").map_or("", |(_, rest)| rest);
            // It parts two words, but is nothing in `.a/* b */:hover`.
            if rest.starts_with(|c: char| c.is_alphanumeric() || "#@-".contains(c)) {
                out.push(' ');
            }
            continue;
        }
        let mut after = rest.chars();
        let length = match after.next() {
            Some('/') => 1,
            Some('\\') => 1 + after.next().map_or(0, char::len_utf8),
            Some(quote) => 1 + end_of_string(&rest[1..], quote),
            None => 0,
        };
        out.push_str(&rest[..length]);
        rest = &rest[length..];
    }
    out + rest
}

/// How long the rest of a string is, with its closing quote.
fn end_of_string(text: &str, quote: char) -> usize {
    let mut escaped = false;
    for (i, c) in text.char_indices() {
        if std::mem::take(&mut escaped) {
            continue;
        }
        match c {
            '\\' => escaped = true,
            _ if c == quote || c == '\n' => return i + 1,
            _ => {}
        }
    }
    text.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn look(css: &str, part: &str) -> Look {
        let sheet = Sheet::parse(css);
        Contract::new(vec![&sheet], true).look(part)
    }

    fn color(value: &str) -> Option<[u8; 4]> {
        let sheet = Sheet::parse(
            ":root { --red: #ff0000; --loop: var(--loop); } @define-color blue_1 #0000ff;",
        );
        let contract = Contract::new(vec![&sheet], true);
        let color = contract.color(value, Rgba([0.0, 1.0, 0.0, 1.0]), DEPTH)?;
        Some(color.0.map(|channel| (channel * 255.0).round() as u8))
    }

    #[test]
    fn colors_are_read() {
        for (value, expected) in [
            ("#102030", [0x10, 0x20, 0x30, 255]),
            ("#10203080", [0x10, 0x20, 0x30, 128]),
            ("transparent", [0, 0, 0, 0]),
            ("rgba(255, 255, 255, 0.2)", [255, 255, 255, 51]),
            ("hsl(120, 100%, 50%)", [0, 255, 0, 255]),
            ("currentColor", [0, 255, 0, 255]),
            ("var(--red)", [255, 0, 0, 255]),
            ("VAR( --red )", [255, 0, 0, 255]),
            ("@blue_1", [0, 0, 255, 255]),
            ("light-dark(#ffffff, #000000)", [0, 0, 0, 255]),
            ("alpha(var(--red), 0.5)", [255, 0, 0, 128]),
            ("alpha(alpha(#ffffff, 0.5), 0.5)", [255, 255, 255, 64]),
            ("mix(#000000, #ffffff, 0.2)", [51, 51, 51, 255]),
            // As GTK 4 has them.
            ("shade(#3584e4, 0.92)", [41, 121, 218, 255]),
            ("shade(#3584e4, 0.5)", [43, 68, 97, 255]),
            ("shade(#808080, 1.5)", [192, 192, 192, 255]),
        ] {
            assert_eq!(color(value), Some(expected), "{value}");
        }
        for value in [
            "",
            "red blue",
            "url(x)",
            "var(--loop)",
            "var(--none)",
            "@none",
            "alpha(#fff)",
            "mix(",
        ] {
            assert_eq!(color(value), None, "{value}");
        }
    }

    #[test]
    fn the_strongest_rule_counts() {
        let part = "window.theshell-settings > box.settings-card > box > button.flat:hover";
        let red = |css: &str| look(css, part).flat() == Rgba([1.0, 0.0, 0.0, 1.0]);
        for css in [
            ".settings-card button { background: #f00; }",
            ".theshell-settings button:hover { background: #f00; } button.flat { background: #000; }",
            "button { background: #000; } button { background: #f00; }",
            ".settings-card > box > button { background: #f00; } button { background: #000; }",
            "button:not(:checked):not(.up) { background: #f00; } button.flat { background: #000; }",
            ".other, .settings-card/* x */button, .flat/**/:hover { background: #f00; }",
            "window.theshell-settings *:hover { background: #f00; }",
            "button { background: #f00; background: nonsense; }",
            "button { background: url(\"a;}.png\") #000; } button { background-image: none; background-color: #f00; }",
        ] {
            assert!(red(css), "{css}");
        }
        for css in [
            ".settings-card > button { background: #f00; }",
            "button:not(.flat) { background: #f00; }",
            "button:not(.up, .flat) { background: #f00; }",
            "button:not(:not(.flat)) { background: #f00; }",
            "button:checked { background: #f00; }",
            "#id button, button[x], box + button, button:nth-child(1) { background: #f00; }",
            ".settings-sidebar button { background: #f00; }",
            "@media print { button { background: #f00; } }",
            "/* button { background: #f00; } */",
        ] {
            assert!(!red(css), "{css}");
        }
    }

    #[test]
    fn a_menu_is_its_body_in_old_themes() {
        let css = ".theshell-menu > contents { background: #000; } .theshell-menu > contents > button { background: #fff; }";
        assert_eq!(
            look(css, "popover.theshell-menu").flat(),
            Rgba([0.0, 0.0, 0.0, 1.0])
        );
        let row = look(css, "popover.theshell-menu > button.menu-item");
        assert_eq!(row.flat(), Rgba([1.0; 4]));
    }

    #[test]
    fn text_has_the_color_of_what_it_is_in() {
        let css = "
            .a { color: #f00; border: 4px solid #000; }
            .a .b { color: alpha(currentColor, 0.5); }
            .c { border: 1px solid alpha(currentColor, 0.5); }";
        let look = look(css, "box.a > box.b > box.c");
        assert_eq!(look.color, Rgba([1.0, 0.0, 0.0, 0.5]));
        assert_eq!(look.border, [(1.0, Rgba([1.0, 0.0, 0.0, 0.25])); 4]);
    }

    #[test]
    fn borders_have_four_sides() {
        let widths = |css: &str| {
            look(&format!("a {{ {css} }}"), "a")
                .border
                .map(|side| side.0)
        };
        assert_eq!(widths("border: 1px solid #fff"), [1.0; 4]);
        assert_eq!(widths("border: 1px solid #fff; border: none"), [0.0; 4]);
        assert_eq!(widths("border-width: 1px"), [0.0; 4]);
        assert_eq!(
            widths("border-bottom: 2px solid #fff"),
            [0.0, 0.0, 2.0, 0.0]
        );
        assert_eq!(
            widths("border-style: solid; border-width: 1px 2px"),
            [1.0, 2.0, 1.0, 2.0]
        );
        assert_eq!(
            widths("border-style: solid; border-width: 1px 2px 3px 4px"),
            [1.0, 2.0, 3.0, 4.0]
        );
        let css =
            "a { border: 1px solid #000; border-top-color: #fff; border-radius: 9px 0 0 9px; }";
        // Wider ones would cover the text.
        assert_eq!(widths("border: 100px solid #fff"), [EDGE; 4]);
        assert_eq!(widths("border: -1px solid #fff"), [0.0; 4]);
        let look = look(css, "a");
        assert_eq!(look.border[0].1, Rgba([1.0; 4]));
        assert_eq!(look.border[2].1, Rgba([0.0, 0.0, 0.0, 1.0]));
        assert_eq!(look.radius, 9.0);
    }

    #[test]
    fn one_color_can_be_made_from_another() {
        let color = |hex: u32| Rgba(hex.to_be_bytes().map(|channel| f32::from(channel) / 255.0));
        for (wanted, below) in [
            (0xffffff42, 0xededed21),
            (0xffffff42, 0x00000000),
            (0x20406080, 0x20406010),
            (0xff0000ff, 0x000000ff),
            (0x112233ff, 0xffffff80),
        ] {
            let (wanted, below) = (color(wanted), color(below));
            let made = wanted.on_top_of(below).over(below);
            for behind in [0x000000ff, 0x808080ff, 0xffffffff].map(color) {
                let (made, wanted) = (made.over(behind).0, wanted.over(behind).0);
                let far = (0..4).map(|i| (made[i] - wanted[i]).abs());
                assert!(far.fold(0.0, f32::max) < 0.01, "{made:?} {wanted:?}");
            }
        }
        for same in [0x00000000, 0xffffff42, 0x20406080] {
            assert_eq!(color(same).on_top_of(color(same)), Rgba::CLEAR);
        }
        // Nothing takes away what is there.
        assert_eq!(Rgba::CLEAR.on_top_of(color(0xffffffff)), Rgba::CLEAR);
    }

    #[test]
    fn only_a_number_counts_as_one() {
        for not in ["nan", "-inf", "1e99"] {
            for made in ["alpha(#fff", "shade(#fff", "mix(#fff, #000"] {
                let css = format!("a {{ background: {made}, {not}); }}");
                assert_eq!(look(&css, "a").flat(), Rgba::CLEAR, "{css}");
            }
        }
        for turns in ["nan", "inf", "1e38"] {
            let css = format!("a {{ background: linear-gradient({turns}turn, #000 nan%, #fff); }}");
            let Paint::Gradient(angle, stops) = &look(&css, "a").images[0] else {
                panic!("no gradient");
            };
            assert_eq!((*angle, stops[0].0), (180.0, 0.0), "{turns}");
        }
    }

    #[test]
    fn gradients_lie_on_top_of_each_other() {
        let white = |part: f32| Rgba([1.0, 1.0, 1.0, part]);
        let grey = |look: &Look, x, y| (look.at(x, y).0[0] * 100.0).round();
        let css = "a { background: linear-gradient(to right, transparent 50%, #ffffff), linear-gradient(to bottom, #333333, #666666) no-repeat; }";
        let both = look(css, "a");
        assert_eq!(
            [(0.0, 0.0), (0.0, 1.0), (0.5, 0.5), (1.0, 0.0)].map(|(x, y)| grey(&both, x, y)),
            [20.0, 40.0, 30.0, 100.0]
        );
        // Stops without a position lie evenly between the others.
        let css = "a { background-image: linear-gradient(#000, #111, #222 80%, #333); }";
        let Paint::Gradient(angle, stops) = &look(css, "a").images[0] else {
            panic!("no gradient");
        };
        assert_eq!(*angle, 180.0);
        assert_eq!(
            stops.iter().map(|stop| stop.0).collect::<Vec<_>>(),
            [0.0, 0.4, 0.8, 1.0]
        );
        // A color that fades to nothing does not turn grey on the way.
        let css = "a { background: linear-gradient(90deg, #ffffff, transparent); }";
        assert_eq!(look(css, "a").at(0.5, 0.0), white(0.5));
        for css in ["to top left", "315deg", "-45deg", "0.875turn"] {
            let look = look(
                &format!("a {{ background: linear-gradient({css}, #000, #fff); }}"),
                "a",
            );
            assert_eq!(
                [grey(&look, 1.0, 1.0), grey(&look, 0.0, 0.0)],
                [0.0, 100.0],
                "{css}"
            );
        }
        let round = look(
            "a { background: radial-gradient(circle at top, #000, #fff); }",
            "a",
        );
        assert_eq!(grey(&round, 0.0, 0.0), 50.0);
    }

    #[test]
    fn shadows_are_read() {
        let css = "a { box-shadow: inset 0 1px 1px alpha(#ffffff, 0.5), 0 4px 14px -6px rgba(0,0,0,0.2); }";
        let shadows = look(css, "a").shadows;
        let [inner, outer] = shadows.as_slice() else {
            panic!("{shadows:?}");
        };
        assert_eq!(
            (inner.inset, inner.y, inner.blur, inner.spread),
            (true, 1.0, 1.0, 0.0)
        );
        assert_eq!(inner.color, Rgba([1.0, 1.0, 1.0, 0.5]));
        assert_eq!(
            (outer.inset, outer.y, outer.blur, outer.spread),
            (false, 4.0, 14.0, -6.0)
        );
        // None of them covers what is beside or on the part.
        for (css, expected) in [
            ("0 999px 0 999px #fff", [0.0, 4.0, 0.0, 4.0]),
            ("-999px 0 20px -999px #fff", [-14.0, 0.0, 20.0, -14.0]),
            ("0 0 999px #fff", [0.0, 0.0, 64.0, 0.0]),
        ] {
            let shadow = &look(&format!("a {{ box-shadow: {css}; }}"), "a").shadows[0];
            let shadow = [shadow.x, shadow.y, shadow.blur, shadow.spread];
            assert_eq!(shadow, expected, "{css}");
        }
        assert!(
            look(&format!("{css} a {{ box-shadow: none; }}"), "a")
                .shadows
                .is_empty()
        );
    }

    #[test]
    fn a_part_has_only_so_many_layers() {
        for layers in [LAYERS, LAYERS + 1] {
            let list = |layer: &str| vec![layer; layers].join(", ");
            let (image, shadow) = (list("linear-gradient(#000, #fff)"), list("0 1px #000"));
            let expected = if layers > LAYERS { 0 } else { layers };
            for name in ["background", "background-image"] {
                let look = look(
                    &format!("a {{ {name}: {image}; box-shadow: {shadow}; }}"),
                    "a",
                );
                assert_eq!([look.images.len(), look.shadows.len()], [expected; 2]);
            }
        }
    }

    #[test]
    fn a_broken_theme_never_ends_in_a_crash() {
        let part = "window.theshell-settings > box.settings-card > button:hover";
        let whole = ".settings-card button:not(.a):hover { background: linear-gradient(1deg, var(--x), alpha(#fff, .1) 5%), \"é\\\"\" url('x'); border: 1px solid; box-shadow: inset 0 1px 2px 3px @y; } :root { --x: mix(#fff, @y, 2); } @define-color y shade(var(--x), -nan); /* ü */ .a > .b + c, * { color: hsla(1,2%,3%,4); }";
        for (cut, _) in whole.char_indices() {
            look(&whole[..cut], part);
            look(&whole[cut..], part);
        }
        // Names that grow without an end.
        let grows = ":root { --a: var(--b) var(--b); --b: var(--a) var(--a); } button { background: var(--a); }";
        assert_eq!(look(grows, part).flat(), Rgba::CLEAR);
        look(
            &format!("button {{ background: {}#fff; }}", "alpha(".repeat(9999)),
            part,
        );
        look(&"(".repeat(99999), part);
        let (nots, ends) = (":not(".repeat(99999), ")".repeat(99999));
        let deep = format!("button{nots}.a{ends} {{ background: red; }}");
        assert_eq!(look(&deep, part).flat(), Rgba::CLEAR);
        let long = format!("linear-gradient({}#fff)", "#fff, ".repeat(9999));
        let long = format!("button {{ background: {long}; }}");
        assert_eq!(look(&long, part).flat(), Rgba::CLEAR);
        let two = "button:not(.a .b), button:not(.a > .b) { background: red; }";
        assert_eq!(look(two, part).flat(), Rgba::CLEAR);
    }
}
