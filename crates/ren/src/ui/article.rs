// SPDX-FileCopyrightText: Copyright 2026  Heinz Wiesinger, Amsterdam, The Netherlands
// SPDX-License-Identifier: GPL-3.0-or-later

//! The article pane: plain text in Slint, or (with `html-view`) the
//! article rendered by Blitz into an image, with input forwarded to it.

#[cfg(feature = "html-view")]
use std::cell::Cell;
use std::cell::RefCell;
use std::rc::Rc;
#[cfg(feature = "html-view")]
use std::time::{Duration, Instant};

use slint::{ComponentHandle, SharedString};

use super::MainWindow;
use crate::article::Article;
#[cfg(feature = "html-view")]
use crate::article::cache::ImageCache;
#[cfg(feature = "html-view")]
use crate::article::find;
#[cfg(feature = "html-view")]
use crate::article::glide::Glide;
#[cfg(feature = "html-view")]
use crate::article::html::{Button, Cursor, HtmlView, Mods, PointerKind};
#[cfg(feature = "html-view")]
use crate::article::{Rgb, Style};
#[cfg(feature = "html-view")]
use ren_tabs::scroll::{SmoothScroll, Wheel};

/// Shows articles in the window's article pane.
pub struct ArticlePane {
    window: slint::Weak<MainWindow>,
    article: Option<Article>,
    /// Whether articles are rendered as HTML, and whether their timings are
    /// printed.
    #[cfg(feature = "html-view")]
    html_mode: Option<bool>,
    /// Whether articles load images from their servers.
    #[cfg(feature = "html-view")]
    load_images: bool,
    /// The images of articles on disk (`articles.image-cache-mib`), shared
    /// with the HTML view's image fetchers.
    #[cfg(feature = "html-view")]
    image_cache: Option<ImageCache>,
    /// The HTML view, created with the first article so that startup
    /// doesn't pay for Blitz.
    #[cfg(feature = "html-view")]
    html: Option<HtmlPane>,
    /// Called with the URL of a clicked link.
    #[cfg(feature = "html-view")]
    on_link: Box<dyn Fn(&str)>,
    /// Whether the window was drawn since the HTML view's last frame.
    #[cfg(feature = "html-view")]
    pacing: Rc<Pacing>,
}

#[cfg(feature = "html-view")]
struct HtmlPane {
    view: HtmlView,
    /// Two frame buffers: Slint still holds the one shown, the other can be
    /// painted into without a copy.
    buffers: [Option<slint::SharedPixelBuffer<slint::Rgba8Pixel>>; 2],
    next: usize,
    cursor: Cursor,
    /// Print timings of each article's first frame.
    measure: bool,
    /// Parse time and start of the article not rendered yet.
    pending_timing: Option<(Duration, Instant)>,
    /// A render is scheduled for after the pending input events.
    render_scheduled: bool,
    /// Gives freed memory back to the system a moment after the article
    /// changed.
    trim_timer: slint::Timer,
    /// Scrolling by keyboard, eased over a few frames.
    glide: Option<Glide>,
    /// Wheel steps, spread over a few frames.
    wheel: SmoothScroll,
    /// Moves the glide and the wheel on by a frame.
    scroll_timer: slint::Timer,
}

/// The time after an article switch until freed memory is given back to
/// the system: the previous article's memory is free then, and switching
/// quickly through articles trims only once.
#[cfg(feature = "html-view")]
const TRIM_DELAY: Duration = Duration::from_secs(1);

/// The time between frames of a keyboard or wheel scroll.
#[cfg(feature = "html-view")]
const SCROLL_FRAME: Duration = ren_tabs::scroll::SMOOTH_TICK;

#[cfg(feature = "html-view")]
impl HtmlPane {
    /// Stops scrolling by keyboard and wheel.
    fn stop_scrolling(&mut self) {
        self.glide = None;
        self.wheel.clear();
        self.scroll_timer.stop();
    }

    /// glibc keeps freed memory in its heap. Blocks of a MiB or more have
    /// mappings of their own, returned when freed
    /// ([`crate::procstat::fix_mmap_threshold`]), but the article's many
    /// smaller ones are freed into the heap.
    fn trim_later(&self) {
        let measure = self.measure;
        self.trim_timer
            .start(slint::TimerMode::SingleShot, TRIM_DELAY, move || {
                let started = Instant::now();
                if crate::procstat::trim_heap() && measure {
                    eprintln!("ren: heap trimmed in {:.1} ms", ms(started.elapsed()));
                }
            });
    }
}

/// Paces the HTML view's frames to the window's. The window takes turns
/// with two frame buffers, but Slint holds the frame it drew last until it
/// draws again: a second frame painted before that would go into a buffer
/// Slint still holds, which costs a copy of it, for a frame never shown.
/// Pointer moves come faster than the software renderer draws a large
/// window, so frames wait for the window to be drawn. Only once that is
/// reported: backends other than winit's (Qt's, the tests') don't.
#[cfg(feature = "html-view")]
struct Pacing {
    /// Drawing the window is reported.
    active: Cell<bool>,
    /// The window was drawn since the last frame.
    drawn: Cell<bool>,
    /// A frame waits for that.
    waiting: Cell<bool>,
}

#[cfg(feature = "html-view")]
impl Pacing {
    fn new() -> Self {
        Self {
            active: Cell::new(false),
            drawn: Cell::new(true),
            waiting: Cell::new(false),
        }
    }

    /// Whether a frame may be painted now; if not, it waits for the window
    /// to be drawn.
    fn may_paint(&self) -> bool {
        let waits = self.active.get() && !self.drawn.get();
        if waits {
            self.waiting.set(true);
        }
        !waits
    }

    fn painted(&self) {
        self.drawn.set(false);
    }

    /// The window is about to be drawn. Returns whether a frame waited.
    fn drawing(&self) -> bool {
        self.active.set(true);
        self.drawn.set(true);
        self.waiting.replace(false)
    }
}

/// To be called before the window is drawn (`geometry::on_window_events`):
/// lets the next frame of the HTML view be painted.
pub fn on_window_drawn(pane: &Rc<RefCell<ArticlePane>>) -> impl Fn() + 'static {
    #[cfg(feature = "html-view")]
    {
        let pane = pane.borrow();
        let (pacing, window) = (pane.pacing.clone(), pane.window.clone());
        move || {
            if pacing.drawing() {
                // After this drawing.
                let window = window.clone();
                slint::Timer::single_shot(Duration::ZERO, move || {
                    if let Some(window) = window.upgrade() {
                        window.invoke_article_render();
                    }
                });
            }
        }
    }
    #[cfg(not(feature = "html-view"))]
    {
        let _ = pane;
        || {}
    }
}

impl ArticlePane {
    /// `html` selects the Blitz view (ignored without `html-view`).
    pub fn new(
        window: &MainWindow,
        html: bool,
        measure: bool,
        on_link: impl Fn(&str) + 'static,
    ) -> Rc<RefCell<Self>> {
        #[cfg(not(feature = "html-view"))]
        let _ = (html, measure, on_link);

        let pane = Rc::new(RefCell::new(Self {
            window: window.as_weak(),
            article: None,
            #[cfg(feature = "html-view")]
            html_mode: html.then_some(measure),
            #[cfg(feature = "html-view")]
            load_images: true,
            #[cfg(feature = "html-view")]
            image_cache: ren_settings::paths::image_cache(|name| std::env::var(name).ok()).map(
                |dir| ImageCache::new(dir, ren_settings::Settings::default().image_cache_bytes()),
            ),
            #[cfg(feature = "html-view")]
            html: None,
            #[cfg(feature = "html-view")]
            on_link: Box::new(on_link),
            #[cfg(feature = "html-view")]
            pacing: Rc::new(Pacing::new()),
        }));
        #[cfg(feature = "html-view")]
        connect(window, &pane);
        pane.borrow_mut().clear();
        pane
    }

    fn window(&self) -> MainWindow {
        self.window
            .upgrade()
            .expect("the pane only lives as long as the window")
    }

    pub fn show(&mut self, article: Article) {
        let window = self.window();
        window.set_welcome(false);
        window.set_article_title(article.title.clone().into());
        window.set_article_meta(article.meta.clone().into());
        window.set_article_content_y(0.0);
        #[cfg(feature = "html-view")]
        if self.html_mode.is_some() {
            window.set_article_body(SharedString::new());
            self.article = Some(article);
            self.load_html();
            // The find bar finds in the new article too.
            if window.get_find_open() && window.get_current_tab() < 0 {
                self.find(&window.get_find_text(), window.get_find_match_case(), 0);
            }
            return;
        }
        window.set_article_body(article.plain_text().into());
        self.article = Some(article);
    }

    pub fn clear(&mut self) {
        self.article = None;
        self.show_placeholder();
        #[cfg(feature = "html-view")]
        if let Some(html) = &mut self.html {
            let window = self
                .window
                .upgrade()
                .expect("the pane only lives as long as the window");
            html.stop_scrolling();
            html.view.clear();
            html.buffers = [None, None];
            window.set_html_view(false);
            window.set_article_image(slint::Image::default());
            window.set_article_scroll_max(0.0);
            window.set_article_images_blocked(false);
            html.trim_later();
        }
    }

    /// Drops the HTML view while the window is hidden: Blitz's document
    /// and the frame buffers. [`resume`](Self::resume) renders the article
    /// again.
    pub fn suspend(&mut self) {
        #[cfg(feature = "html-view")]
        if self.html.take().is_some() {
            let window = self.window();
            window.set_article_image(slint::Image::default());
            window.set_article_scroll_max(0.0);
        }
    }

    /// Shows the article again after [`suspend`](Self::suspend).
    pub fn resume(&mut self) {
        #[cfg(feature = "html-view")]
        if self.html.is_none() {
            self.load_html();
        }
    }

    /// Whether articles load images from their servers, from the next one
    /// on.
    pub fn set_load_images(&mut self, load: bool) {
        #[cfg(feature = "html-view")]
        {
            self.load_images = load;
        }
        #[cfg(not(feature = "html-view"))]
        let _ = load;
    }

    /// The most disk space for the images of articles.
    pub fn set_image_cache_bytes(&mut self, bytes: u64) {
        #[cfg(feature = "html-view")]
        if let Some(cache) = &self.image_cache {
            cache.set_max_bytes(bytes);
        }
        #[cfg(not(feature = "html-view"))]
        let _ = bytes;
    }

    /// Shows the article again with the images from their servers.
    pub fn load_images_once(&mut self) {
        #[cfg(feature = "html-view")]
        self.load_html_with(true);
    }

    /// What happened to the images of the articles shown, for
    /// measurements; `None` without the HTML view.
    pub fn image_stats(&self) -> Option<String> {
        #[cfg(feature = "html-view")]
        return self
            .html
            .as_ref()
            .map(|html| html.view.image_stats().to_string());
        #[cfg(not(feature = "html-view"))]
        None
    }

    /// Puts `text` on the clipboard (only with the HTML view, which has
    /// the clipboard).
    pub fn copy_text(&self, text: &str) {
        #[cfg(feature = "html-view")]
        if let Some(html) = &self.html {
            html.view.copy_text(text);
        }
        #[cfg(not(feature = "html-view"))]
        let _ = text;
    }

    /// Shows the welcome page instead of an article.
    fn show_placeholder(&self) {
        let window = self.window();
        window.set_article_title(SharedString::new());
        window.set_article_meta(SharedString::new());
        window.set_article_body(SharedString::new());
        window.set_welcome(true);
    }
}

#[cfg(feature = "html-view")]
impl ArticlePane {
    fn style(window: &MainWindow) -> Style {
        let rgb = |brush: slint::Brush| {
            let c = brush.color();
            Rgb(c.red(), c.green(), c.blue())
        };
        Style {
            background: rgb(window.get_article_background()),
            foreground: rgb(window.get_article_foreground()),
            link: rgb(window.get_article_link()),
            dark: window.get_dark(),
        }
    }

    fn create_html_pane(&self, measure: bool) -> HtmlPane {
        let weak = self.window.clone();
        let cache = self.image_cache.clone();
        HtmlPane {
            view: HtmlView::new(
                move || {
                    let weak = weak.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(window) = weak.upgrade() {
                            window.invoke_article_render();
                        }
                    });
                },
                cache,
            ),
            buffers: [None, None],
            next: 0,
            cursor: Cursor::Default,
            measure,
            pending_timing: None,
            render_scheduled: false,
            trim_timer: slint::Timer::default(),
            glide: None,
            wheel: SmoothScroll::default(),
            scroll_timer: slint::Timer::default(),
        }
    }

    /// (Re)builds the document of the current article, e.g. after the
    /// colour scheme changed.
    fn load_html(&mut self) {
        self.load_html_with(false);
    }

    /// (Re)builds the document of the current article, loading images
    /// from their servers if the setting or `load_images` says so.
    fn load_html_with(&mut self, load_images: bool) {
        let (Some(measure), Some(article)) = (self.html_mode, &self.article) else {
            return;
        };
        let load_images = load_images || self.load_images;
        if self.html.is_none() {
            self.html = Some(self.create_html_pane(measure));
        }
        let window = self.window();
        let style = Self::style(&window);
        let Some(html) = &mut self.html else {
            return;
        };
        html.stop_scrolling();
        // Images are scaled for the size and scale factor known when the
        // document is created.
        set_view_size(&window, &mut html.view);
        let started = Instant::now();
        let document = article.html_document(&style);
        html.view.show(
            &document,
            article.url.as_deref(),
            style.dark,
            style.selection(),
            load_images,
        );
        html.pending_timing = Some((started.elapsed(), started));
        html.trim_later();
        window.set_html_view(true);
        self.render();
    }

    /// Renders after the input events already queued are handled, so a
    /// burst of events (a high-resolution wheel, fast pointer moves) costs
    /// one frame, not one per event.
    fn schedule_render(&mut self) {
        let Some(html) = &mut self.html else {
            return;
        };
        if html.render_scheduled {
            return;
        }
        html.render_scheduled = true;
        let weak = self.window.clone();
        slint::Timer::single_shot(Duration::ZERO, move || {
            if let Some(window) = weak.upgrade() {
                window.invoke_article_render();
            }
        });
    }

    /// Renders the HTML view if anything changed.
    fn render(&mut self) {
        let window = self.window();
        let Some(html) = &mut self.html else {
            return;
        };
        html.render_scheduled = false;
        if window.get_current_tab() >= 0 {
            // A page is shown: the frames and the renderer go until the
            // article is shown again, which paints it again.
            html.stop_scrolling();
            html.view.release_renderer();
            if html.buffers.iter().any(Option::is_some) {
                html.buffers = [None, None];
                window.set_article_image(slint::Image::default());
            }
            return;
        }
        let (width, height) = set_view_size(&window, &mut html.view);

        if html.view.needs_render() && self.pacing.may_paint() {
            self.pacing.painted();
            let slot = html.next;
            // The frames take turns: a buffer kept holds the one before last.
            let (mut buffer, age) = match html.buffers[slot].take() {
                Some(b) if b.width() == width && b.height() == height => (b, Some(2)),
                _ => (slint::SharedPixelBuffer::new(width, height), None),
            };
            let (layout, paint) = html.view.render(buffer.make_mut_bytes(), age);
            window.set_article_image(slint::Image::from_rgba8_premultiplied(buffer.clone()));
            html.buffers[slot] = Some(buffer);
            html.next = 1 - slot;

            if let Some((parse, started)) = html.pending_timing.take()
                && html.measure
            {
                eprintln!(
                    "ren: article rendered: parse {:.1} ms, style+layout {:.1} ms, paint {:.1} ms, \
                     total {:.1} ms ({width}x{height})",
                    ms(parse),
                    ms(layout),
                    ms(paint),
                    ms(started.elapsed()),
                );
            }
        }

        let blocked = html.view.images_blocked();
        if window.get_article_images_blocked() != blocked {
            window.set_article_images_blocked(blocked);
        }

        let (offset, max, _) = html.view.vertical_scroll();
        if window.get_article_scroll_y() != offset {
            window.set_article_scroll_y(offset);
        }
        if window.get_article_scroll_max() != max {
            window.set_article_scroll_max(max);
        }

        let cursor = html.view.cursor();
        if cursor != html.cursor {
            html.cursor = cursor;
            window.set_article_cursor(match cursor {
                Cursor::Default => 0,
                Cursor::Pointer => 1,
                Cursor::Text => 2,
            });
        }

        for url in html.view.take_link_clicks() {
            (self.on_link)(&url);
        }
    }

    fn pointer(&mut self, kind: i32, button: i32, x: f32, y: f32, mods: i32) {
        let Some(html) = &mut self.html else {
            return;
        };
        let button = match button {
            1 => Button::Middle,
            2 => Button::Right,
            _ => Button::Left,
        };
        let kind = match kind {
            0 => PointerKind::Down(button),
            1 => PointerKind::Up(button),
            _ => PointerKind::Move,
        };
        html.view.pointer(kind, x, y, decode_mods(mods));
        self.schedule_render();
    }

    /// A wheel step: long ones (a mouse's) are spread over a few frames,
    /// as in the tabs; with modifiers, or short ones (a touchpad's), go at
    /// once.
    fn scroll(&mut self, dx: f32, dy: f32, mods: i32) {
        let Some(html) = &mut self.html else {
            return;
        };
        html.glide = None;
        let mods = decode_mods(mods);
        if mods != Mods::default() {
            html.wheel.clear();
            html.view.wheel(dx, dy, mods);
            self.schedule_render();
            return;
        }
        let wheel = Wheel {
            dx,
            dy,
            x: 0.0,
            y: 0.0,
        };
        if let Some(at_once) = html.wheel.add(wheel, Instant::now()) {
            html.view.wheel(at_once.dx, at_once.dy, mods);
            self.schedule_render();
        }
        self.scroll_step();
    }

    fn scroll_to(&mut self, y: f32) {
        let Some(html) = &mut self.html else {
            return;
        };
        html.stop_scrolling();
        html.view.scroll_to(y);
        self.schedule_render();
    }

    /// Scrolls by `dy` logical pixels (positive: towards the top) for a
    /// key, smoothly: from where the last key was going.
    fn key_scroll(&mut self, dy: f32) {
        let Some(html) = &mut self.html else {
            return;
        };
        let (offset, max, _) = html.view.vertical_scroll();
        let base = html.glide.as_ref().map_or(offset, Glide::target);
        let to = (base - dy).clamp(0.0, max);
        html.glide = Some(Glide::new(offset, to, Instant::now()));
        html.wheel.clear();
        self.scroll_step();
    }

    /// Moves a keyboard or wheel scroll on by a frame, and keeps the timer
    /// for the next one running while there is one.
    fn scroll_step(&mut self) {
        let weak = self.window.clone();
        let Some(html) = &mut self.html else {
            return;
        };
        let now = Instant::now();
        let mut moved = false;
        // The timer paces the parts.
        if let Some(step) = html.wheel.step(now) {
            html.view.wheel(step.dx, step.dy, Mods::default());
            moved = true;
        }
        if let Some(glide) = html.glide {
            let (offset, done) = glide.at(now);
            html.view.scroll_to(offset);
            if done {
                html.glide = None;
            }
            moved = true;
        }
        if html.glide.is_none() && html.wheel.next_tick().is_none() {
            html.scroll_timer.stop();
        } else if !html.scroll_timer.running() {
            html.scroll_timer
                .start(slint::TimerMode::Repeated, SCROLL_FRAME, move || {
                    if let Some(window) = weak.upgrade() {
                        window.invoke_article_glide();
                    }
                });
        }
        if moved {
            self.schedule_render();
        }
    }

    fn key(&mut self, text: &str, mods: i32) -> bool {
        let Some(html) = &mut self.html else {
            return false;
        };
        let handled = html.view.key(text, decode_mods(mods));
        self.schedule_render();
        handled
    }

    fn copy(&mut self) {
        if let Some(html) = &mut self.html {
            html.view.copy();
        }
    }

    fn select_all(&mut self) {
        if let Some(html) = &mut self.html {
            html.view.select_all();
            self.schedule_render();
        }
    }

    /// Finds `text` in the article for the find bar (`step` as in
    /// [`find::step_from`]) and says what it found.
    fn find(&mut self, text: &str, match_case: bool, step: i32) {
        let (current, total) = match &mut self.html {
            Some(html) => html.view.find(text, match_case, find::step_from(step)),
            None => (0, 0),
        };
        self.window()
            .set_find_status(find::status(text, current, total).into());
        self.schedule_render();
    }

    /// The URL of the link at `x`, `y` (logical pixels), or an empty string.
    fn link_at(&self, x: f32, y: f32) -> SharedString {
        self.html
            .as_ref()
            .and_then(|html| html.view.link_at(x, y))
            .unwrap_or_default()
            .into()
    }
}

/// Gives the view the pane's size in physical pixels, and returns it.
#[cfg(feature = "html-view")]
fn set_view_size(window: &MainWindow, view: &mut HtmlView) -> (u32, u32) {
    let scale = window.window().scale_factor();
    let width = (window.get_article_width() * scale).round().max(1.0) as u32;
    let height = (window.get_article_height() * scale).round().max(1.0) as u32;
    view.set_size(width, height, scale);
    (width, height)
}

#[cfg(feature = "html-view")]
fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1_000.0
}

#[cfg(feature = "html-view")]
fn decode_mods(mods: i32) -> Mods {
    Mods {
        control: mods & 1 != 0,
        shift: mods & 2 != 0,
        alt: mods & 4 != 0,
        meta: mods & 8 != 0,
    }
}

/// Forwards the pane's callbacks.
#[cfg(feature = "html-view")]
fn connect(window: &MainWindow, pane: &Rc<RefCell<ArticlePane>>) {
    let weak = Rc::downgrade(pane);
    let with = move |f: &dyn Fn(&mut ArticlePane)| {
        if let Some(pane) = weak.upgrade() {
            f(&mut pane.borrow_mut());
        }
    };
    let w = with.clone();
    window.on_article_pointer(move |kind, button, x, y, mods| {
        w(&|p| p.pointer(kind, button, x, y, mods));
    });
    let w = with.clone();
    window.on_article_scroll(move |dx, dy, mods| w(&|p| p.scroll(dx, dy, mods)));
    let w = with.clone();
    window.on_article_scroll_to(move |y| w(&|p| p.scroll_to(y)));
    let w = with.clone();
    window.on_article_key_scroll(move |dy| w(&|p| p.key_scroll(dy)));
    let w = with.clone();
    window.on_article_glide(move || w(&|p| p.scroll_step()));
    let weak = Rc::downgrade(pane);
    window.on_article_key(move |text, mods| {
        weak.upgrade()
            .is_some_and(|pane| pane.borrow_mut().key(&text, mods))
    });
    let w = with.clone();
    window.on_article_resized(move || w(&|p| p.render()));
    let w = with.clone();
    window.on_article_render(move || w(&|p| p.render()));
    let w = with.clone();
    window.on_article_theme_changed(move || w(&|p| p.load_html()));
    let w = with.clone();
    window.on_article_select_all(move || w(&|p| p.select_all()));
    let w = with.clone();
    window.on_article_find(move |text, match_case, step| w(&|p| p.find(&text, match_case, step)));
    window.on_article_copy(move || with(&|p| p.copy()));
    let weak = Rc::downgrade(pane);
    window.on_article_link_at(move |x, y| {
        weak.upgrade()
            .map(|pane| pane.borrow().link_at(x, y))
            .unwrap_or_default()
    });
}

#[cfg(all(test, feature = "html-view"))]
mod tests {
    use super::Pacing;

    #[test]
    fn frames_wait_for_the_window_to_be_drawn() {
        let pacing = Pacing::new();
        // Until drawing is reported, frames don't wait.
        assert!(pacing.may_paint());
        pacing.painted();
        assert!(pacing.may_paint());
        pacing.painted();
        assert!(!pacing.drawing());

        // Then one frame per drawing.
        assert!(pacing.may_paint());
        pacing.painted();
        assert!(!pacing.may_paint());
        assert!(!pacing.may_paint());
        // The frame that waited is painted after the drawing.
        assert!(pacing.drawing());
        assert!(pacing.may_paint());
        pacing.painted();
        // A drawing without a waiting frame lets the next one through.
        assert!(!pacing.drawing());
        assert!(pacing.may_paint());
    }
}
