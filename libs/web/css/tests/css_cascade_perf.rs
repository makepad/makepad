#![forbid(unsafe_code)]

use makepad_web_css::{
    parse_stylesheet, ComputedStyle, ContainerScope, PseudoElement, PseudoState, SelectorElement,
    StyleEngine, ViewportCtx,
};
use std::hint::black_box;
use std::time::Instant;

// A feed of article cards, each with a heading, link, badge and input.
#[derive(Clone, Copy)]
struct Element {
    index: usize,
    count: usize,
}

impl Element {
    fn card_index(self) -> usize {
        1 + (self.index - 1) / 5 * 5
    }

    fn at(self, index: usize) -> Option<Self> {
        (index < self.count).then_some(Self { index, ..self })
    }

    fn class(self) -> &'static str {
        match self.local_name() {
            "main" => "feed",
            "article" => "card",
            "h2" => "title",
            "a" => "permalink",
            "span" => "badge",
            _ => "filter",
        }
    }
}

impl SelectorElement for Element {
    fn local_name(&self) -> &str {
        if self.index == 0 { return "main"; }
        ["article", "h2", "a", "span", "input"][(self.index - 1) % 5]
    }
    fn id(&self) -> Option<&str> {
        (self.index == 1).then_some("lead")
    }
    fn has_class(self, class: &str) -> bool {
        self.class() == class
    }
    fn attr(&self, name: &str) -> Option<&str> {
        match name {
            "class" => Some(self.class()),
            "id" => self.id(),
            "href" if self.local_name() == "a" => Some("#lead"),
            "type" if self.local_name() == "input" => Some("search"),
            "data-status" if self.local_name() == "span" => Some("new"),
            _ => None,
        }
    }
    fn parent_element(self) -> Option<Self> {
        if self.is_root() { return None; }
        let card = self.card_index();
        self.at(if self.index == card { 0 } else { card })
    }
    fn prev_element_sibling(self) -> Option<Self> {
        match self.index {
            0 | 1 => None,
            i if i == self.card_index() => self.at(i - 5),
            i if i == self.card_index() + 1 => None,
            i => self.at(i - 1),
        }
    }
    fn next_element_sibling(self) -> Option<Self> {
        match self.index {
            0 => None,
            i if i == self.card_index() => self.at(i + 5),
            i if i == self.card_index() + 4 => None,
            i => self.at(i + 1),
        }
    }
    fn first_element_child(self) -> Option<Self> {
        if self.is_root() || self.index == self.card_index() { self.at(self.index + 1) } else { None }
    }
    fn is_empty(self) -> bool { self.first_element_child().is_none() }
    fn is_root(self) -> bool { self.index == 0 }
    fn pseudo_state(self) -> PseudoState { PseudoState::default() }
}

#[test]
fn scoped_element_and_pseudo_cascade() {
    let mut engine = StyleEngine::new();
    engine.add_author_stylesheet(parse_stylesheet(r#"
        main { color: #24292f; font-family: sans-serif }
        .card { padding: 8px 12px; margin-bottom: 6px }
        #lead { border: 1px solid #0969da }
        .feed .card > .title { font-weight: bold }
        a[href] { text-decoration: underline }
        input[type=search] { padding-left: 4px }
        [data-status=new] { color: #0969da }
        @media (min-width: 800px) { .feed .card { width: 720px } }
        @media (max-width: 600px) { .card { width: 100% } }
        .card .badge::before { content: "+" }
    "#));
    let vp = ViewportCtx { width: 1280.0, height: 800.0, ..Default::default() };
    for count in [2000, 5000, 10000] {
        let mut feed: Option<ComputedStyle> = None;
        let mut card: Option<ComputedStyle> = None;
        let mut generated = 0;
        let start = Instant::now();
        for index in 0..count {
            let el = Element { index, count };
            let parent = match el.local_name() {
                "main" => None,
                "article" => feed.as_ref(),
                _ => card.as_ref(),
            };
            let style = engine.compute_style_scoped_cq(
                el, parent, &[], vp, None, Default::default(), ContainerScope::EMPTY,
            );
            for pseudo in [PseudoElement::Before, PseudoElement::After, PseudoElement::Marker] {
                let result = engine.compute_pseudo_style_scoped_cq(
                    el, pseudo, &style, vp, Default::default(), ContainerScope::EMPTY,
                );
                generated += usize::from(black_box(result).is_some());
            }
            match el.local_name() {
                "main" => feed = Some(style),
                "article" => card = Some(style),
                _ => drop(black_box(style)),
            }
        }
        let style_ms = start.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(generated, count / 5, "one ::before per badge at n={count}");
        eprintln!("CSS_CASCADE_BENCH n={count} style_ms={style_ms:.3}");
    }
}
