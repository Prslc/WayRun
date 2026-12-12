mod builtin;
mod cache;
mod queue;
mod raster;
mod render;

use std::sync::mpsc;
use std::sync::mpsc::Sender;
use std::thread;

use tiny_skia::{FillRule, Mask, PathBuilder, Pixmap, PixmapPaint, Transform};
use wayrun_core::wire::IconShape;

use self::cache::{Cache, Variant};
use self::queue::DecodeQueue;
use self::render::{render, render_glyph};

/// One decode a frame asked for: what the worker renders and the key it lands
/// under, so a repeat ask is told apart from a first one.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct IconKey {
    path: String,
    variant: Variant,
}

/// One icon draw: the file, the box it fits and how it lands.
pub struct IconDraw<'a> {
    pub path: &'a str,
    pub x: f32,
    pub y: f32,
    pub size: u32,
    pub opacity: f32,
    pub shape: IconShape,
}

pub struct IconCache {
    cache: Cache,
    queue: DecodeQueue,
}

impl IconCache {
    pub fn new(jobs: Sender<(u64, IconKey)>) -> Self {
        Self {
            cache: Cache::default(),
            queue: DecodeQueue::new(jobs),
        }
    }

    pub fn clear(&mut self) {
        self.queue.clear();
        self.cache = Cache::default();
    }

    pub fn discard_queued(&mut self) {
        self.queue.discard_queued();
    }

    pub(crate) fn begin_frame(&mut self) {
        self.queue.begin_frame();
    }

    pub fn log_stats(&self) {
        let (bytes, misses, aspects) = self.cache.stats();
        eprintln!(
            "wayrun: icons queue_peak={} bytes={bytes} misses={misses} aspects={aspects}",
            self.queue.peak()
        );
    }

    pub fn aspect(&mut self, path: &str) -> Option<(u32, u32)> {
        self.cache.aspect(path)
    }

    pub fn drop_tinted(&mut self) {
        self.queue.invalidate(|key| key.variant.tint.is_some());
        self.cache.drop_tinted();
    }

    pub fn warm(&mut self, path: &str, size: u32, shape: IconShape) {
        let variant = Variant {
            size,
            shape,
            tint: None,
        };
        if self.cache.lookup(path, variant).is_none() {
            self.queue.request(variant.key(path), true);
        }
    }

    pub fn warm_tinted(&mut self, path: &str, size: u32, color: [u8; 3], shape: IconShape) {
        let variant = Variant {
            size,
            shape,
            tint: Some(color),
        };
        if self.cache.lookup(path, variant).is_none() {
            self.queue.request(variant.key(path), false);
        }
    }

    pub fn insert(&mut self, id: u64, key: IconKey, icon: Option<Pixmap>) -> bool {
        if !self.queue.complete(id, &key) {
            return false;
        }
        self.cache.insert(key.path, key.variant, icon);
        true
    }

    pub fn forget(&mut self, path: &str) {
        self.queue.invalidate(|key| key.path == path);
        self.cache.forget(path);
    }

    pub fn draw_tinted(&mut self, target: &mut Pixmap, draw: IconDraw<'_>, color: [u8; 3]) {
        self.draw_icon(target, draw, Some(color));
    }

    pub fn draw(&mut self, target: &mut Pixmap, draw: IconDraw<'_>) {
        self.draw_icon(target, draw, None);
    }

    fn draw_icon(&mut self, target: &mut Pixmap, draw: IconDraw<'_>, tint: Option<[u8; 3]>) {
        let IconDraw {
            path,
            x,
            y,
            size,
            opacity,
            shape,
        } = draw;
        let variant = Variant { size, shape, tint };
        let icon = match self.cache.lookup(path, variant) {
            Some(Some(icon)) => icon,
            Some(None) => return,
            None => {
                self.queue.request(variant.key(path), true);
                return;
            }
        };
        let scale = size as f32 / icon.width() as f32;
        target.draw_pixmap(
            0,
            0,
            icon.as_ref(),
            &PixmapPaint {
                opacity: opacity.clamp(0.0, 1.0),
                ..PixmapPaint::default()
            },
            Transform::from_scale(scale, scale).post_translate(x.round(), y.round()),
            None,
        );
    }
}

impl Variant {
    fn key(self, path: &str) -> IconKey {
        IconKey {
            path: path.to_owned(),
            variant: self,
        }
    }
}

// Leave room for row icons alongside the largest retained preview.
const MAX_DECODE_SIDE: u32 = 1536;

/// The worker returns the request ID even for an unreadable image.
pub fn spawn_worker<F>(done: F) -> Sender<(u64, IconKey)>
where
    F: Fn((u64, IconKey, Option<Pixmap>)) -> bool + Send + 'static,
{
    let (jobs, queue) = mpsc::channel::<(u64, IconKey)>();
    thread::spawn(move || {
        while let Ok((id, key)) = queue.recv() {
            let Variant { size, shape, tint } = key.variant;
            let size = size.min(MAX_DECODE_SIDE);
            let icon = match tint {
                None => render(&key.path, size),
                Some(color) => render_glyph(&key.path, size, color),
            }
            .map(|mut icon| {
                clip(&mut icon, shape);
                icon
            });
            if !done((id, key, icon)) {
                break;
            }
        }
    });
    jobs
}

/// Clip a decoded icon to its box shape; the mask runs on the decode thread, so
/// a frame never scans pixels.
fn clip(icon: &mut Pixmap, shape: IconShape) {
    match shape {
        IconShape::Square => return,
        IconShape::Circle => {}
    }
    let width = icon.width() as f32;
    let height = icon.height() as f32;
    let Some(path) = PathBuilder::from_circle(width / 2.0, height / 2.0, width.min(height) / 2.0)
    else {
        return;
    };
    let Some(mut mask) = Mask::new(icon.width(), icon.height()) else {
        return;
    };
    mask.fill_path(&path, FillRule::Winding, true, Transform::identity());
    icon.apply_mask(&mask);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;
    use std::fs;
    use std::path::PathBuf;
    use std::time::Duration;
    use tiny_skia::Color;

    #[test]
    fn long_preview_sessions_bound_bitmaps_misses_and_dimensions() {
        let (mut cache, queue) = test_cache();
        for i in 0..608 {
            let path = format!("/nonexistent/{i}.png");
            cache.aspect(&path);
            cache.warm(&path, 512, IconShape::Square);
            let (id, key) = queue.try_recv().unwrap();
            let image = (i < 96).then(|| Pixmap::new(512, 512).unwrap());
            assert!(cache.insert(id, key, image));
        }
        assert_eq!(cache.cache.stats(), (16 * 1024 * 1024, 128, 128));
        cache.clear();
        assert_eq!(cache.cache.stats(), (0, 0, 0));
        assert_eq!(cache.queue.peak(), 0);
    }

    #[test]
    fn a_recent_preview_survives_eviction_by_a_tinted_icon() {
        let (mut cache, queue) = test_cache();
        for i in 0..16 {
            cache.warm(&i.to_string(), 512, IconShape::Square);
            let (id, key) = queue.try_recv().unwrap();
            cache.insert(id, key, Pixmap::new(512, 512));
        }
        cache.warm("0", 512, IconShape::Square);
        cache.warm_tinted("0", 512, [0; 3], IconShape::Square);
        let (id, key) = queue.try_recv().unwrap();
        cache.insert(id, key, Pixmap::new(512, 512));
        assert_eq!(cache.cache.stats().0, 16 * 1024 * 1024);
        cache.drop_tinted();
        assert_eq!(cache.cache.stats().0, 15 * 1024 * 1024);
        cache.warm("0", 512, IconShape::Square);
        cache.warm("1", 512, IconShape::Square);
        assert_eq!(queue.try_recv().unwrap().1.path, "1");
        cache.forget("0");
        assert_eq!(cache.cache.stats().0, 14 * 1024 * 1024);
    }

    #[test]
    fn a_large_preview_keeps_its_draw_box_after_decode_is_capped() {
        let path = red_png("wayrun-icon-large-preview.png");
        let (done, results) = mpsc::channel();
        let mut cache = IconCache::new(spawn_worker(move |result| done.send(result).is_ok()));
        let side = MAX_DECODE_SIDE * 2;
        let mut target = Pixmap::new(8, 8).unwrap();
        let draw = || {
            plain(
                path.to_str().unwrap(),
                4.0 - side as f32,
                4.0 - side as f32,
                side,
            )
        };
        cache.draw(&mut target, draw());
        let (id, key, icon) = results.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(icon.as_ref().unwrap().width(), MAX_DECODE_SIDE);
        assert!(cache.insert(id, key, icon));
        cache.draw(&mut target, draw());
        assert!(target.pixel(2, 2).unwrap().alpha() > 0);
        assert_eq!(target.pixel(5, 5).unwrap().alpha(), 0);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn visible_requests_promote_once_and_displace_warm_entries() {
        let (mut cache, queue) = test_cache();
        let color = [20, 30, 40];
        cache.warm("running", 30, IconShape::Square);
        let (id, key) = queue.try_recv().unwrap();
        for i in 0..1024 {
            cache.warm_tinted(&format!("item-{i}"), 30, color, IconShape::Square);
        }
        let mut target = Pixmap::new(30, 30).unwrap();
        cache.draw(&mut target, plain("visible", 0.0, 0.0, 30));
        for _ in 0..2 {
            cache.draw_tinted(&mut target, plain("item-7", 0.0, 0.0, 30), color);
        }
        assert_eq!(cache.queue.peak(), queue::MAX_PENDING);
        assert!(queue.try_recv().is_err());
        cache.insert(id, key, None);
        let mut decoded = Vec::new();
        while let Ok((id, key)) = queue.try_recv() {
            decoded.push(key.path.clone());
            cache.insert(id, key, None);
        }
        assert_eq!(&decoded[..2], ["visible", "item-7"]);
        assert_eq!(decoded.len(), queue::MAX_PENDING - 1);
        assert_eq!(decoded.iter().filter(|path| *path == "item-7").count(), 1);
        cache.warm_tinted("item-30", 30, color, IconShape::Square);
        assert_eq!(queue.try_recv().unwrap().1.path, "item-30");
    }

    #[test]
    fn a_new_frame_replaces_old_previews_and_new_results_replace_warmups() {
        let (mut cache, queue) = test_cache();
        cache.warm("running", 30, IconShape::Square);
        cache.warm_tinted("old-action", 30, [0; 3], IconShape::Square);
        cache.discard_queued();
        let mut target = Pixmap::new(30, 30).unwrap();
        for i in 0..100 {
            cache.begin_frame();
            cache.draw(&mut target, plain(&i.to_string(), 0.0, 0.0, 30));
        }
        let (id, key) = queue.try_recv().unwrap();
        cache.insert(id, key, None);
        let (id, key) = queue.try_recv().unwrap();
        assert_eq!(key.path, "99");
        cache.insert(id, key, None);
        assert!(queue.try_recv().is_err());
        cache.warm("12", 30, IconShape::Square);
        assert_eq!(queue.try_recv().unwrap().1.path, "12");
    }

    #[test]
    fn invalidation_before_delivery_keeps_a_same_key_retry_alive() {
        for tinted in [false, true] {
            let (mut cache, queue) = test_cache();
            let request = |cache: &mut IconCache| {
                if tinted {
                    cache.warm_tinted("icon", 30, [0; 3], IconShape::Square);
                } else {
                    cache.warm("icon", 30, IconShape::Square);
                }
            };
            request(&mut cache);
            let (old, key) = queue.try_recv().unwrap();
            if tinted {
                cache.drop_tinted();
            } else {
                cache.forget("icon");
            }
            request(&mut cache);
            assert!(!cache.insert(old, key.clone(), None));
            let (id, retry) = queue.try_recv().unwrap();
            assert_eq!(key, retry);
            assert!(!cache.insert(old, key, None));
            assert!(cache.insert(id, retry, Pixmap::new(30, 30)));
            assert_eq!(cache.cache.stats(), (3600, 0, 0));
        }
    }

    /// A PNG on disk is the shape `render` accepts, so the test writes one: an
    /// opaque red square.
    fn red_png(name: &str) -> PathBuf {
        let mut source = Pixmap::new(4, 4).unwrap();
        source.fill(Color::from_rgba8(255, 0, 0, 255));
        let path = env::temp_dir().join(name);
        fs::write(&path, source.encode_png().unwrap()).unwrap();
        path
    }

    /// The cache plus the queue the worker would drain.
    fn test_cache() -> (IconCache, mpsc::Receiver<(u64, IconKey)>) {
        let (jobs, queued) = mpsc::channel();
        (IconCache::new(jobs), queued)
    }

    /// A plain draw at full opacity: what a settled frame asks for.
    fn plain(path: &str, x: f32, y: f32, size: u32) -> IconDraw<'_> {
        IconDraw {
            path,
            x,
            y,
            size,
            opacity: 1.0,
            shape: IconShape::Square,
        }
    }

    /// Store what the worker would deliver for a plain icon.
    fn deliver(cache: &mut IconCache, path: &str, size: u32) {
        cache.cache.insert(
            path.to_owned(),
            Variant {
                size,
                shape: IconShape::Square,
                tint: None,
            },
            render(path, size),
        );
    }

    /// Store what the worker would deliver for a tinted glyph.
    fn deliver_tinted(cache: &mut IconCache, path: &str, size: u32, color: [u8; 3]) {
        cache.cache.insert(
            path.to_owned(),
            Variant {
                size,
                shape: IconShape::Square,
                tint: Some(color),
            },
            render_glyph(path, size, color),
        );
    }

    #[test]
    fn a_png_icon_is_decoded_and_drawn_inside_its_box() {
        let path = red_png("wayrun-icon-test.png");
        let (mut cache, _queued) = test_cache();
        let mut target = Pixmap::new(34, 34).unwrap();

        deliver(&mut cache, path.to_str().unwrap(), 30);
        cache.draw(&mut target, plain(path.to_str().unwrap(), 2.0, 2.0, 30));

        let centre = target.pixel(17, 17).unwrap();
        assert_eq!(centre.alpha(), 255, "the square is drawn");
        assert_eq!((centre.red(), centre.green(), centre.blue()), (255, 0, 0));

        // the box starts at (2,2) and is 30 wide: nothing outside it
        assert_eq!(target.pixel(0, 0).unwrap().alpha(), 0, "outside, top-left");
        assert_eq!(
            target.pixel(33, 33).unwrap().alpha(),
            0,
            "outside, bottom-right"
        );
        assert!(target.pixel(15, 15).unwrap().alpha() > 0, "inside the box");

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn a_circle_icon_clips_the_box_corners() {
        let path = red_png("wayrun-icon-circle.png");
        let mut icon = render(path.to_str().unwrap(), 30).unwrap();
        clip(&mut icon, IconShape::Circle);

        assert_eq!(icon.pixel(15, 15).unwrap().alpha(), 255, "the centre stays");
        assert_eq!(icon.pixel(0, 0).unwrap().alpha(), 0, "a corner is clipped");
        assert!(icon.pixel(15, 2).unwrap().alpha() > 0, "the top edge stays");

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn an_svg_icon_is_rendered_without_the_text_feature() {
        // `resvg` is built without `text`/`system-fonts`; path-only SVGs, which
        // is what every theme and plugin icon is, must still render.
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"><rect width="10" height="10" fill="#ff0000"/></svg>"##;
        let path = env::temp_dir().join("wayrun-icon-test.svg");
        fs::write(&path, svg).unwrap();

        let (mut cache, _queued) = test_cache();
        let mut target = Pixmap::new(34, 34).unwrap();
        deliver(&mut cache, path.to_str().unwrap(), 30);
        cache.draw(&mut target, plain(path.to_str().unwrap(), 2.0, 2.0, 30));

        let centre = target.pixel(17, 17).unwrap();
        assert_eq!(centre.alpha(), 255, "the square is drawn");
        assert_eq!((centre.red(), centre.green(), centre.blue()), (255, 0, 0));

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn a_greyscale_glyph_is_tinted_to_the_theme_colour() {
        // a `#444` silhouette, the shape a Papirus action icon has on this box
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"><rect width="10" height="10" fill="#444444"/></svg>"##;
        let path = env::temp_dir().join("wayrun-icon-tint.svg");
        fs::write(&path, svg).unwrap();

        let (mut cache, _queued) = test_cache();
        let mut target = Pixmap::new(34, 34).unwrap();
        deliver_tinted(&mut cache, path.to_str().unwrap(), 30, [241, 223, 218]);
        cache.draw_tinted(
            &mut target,
            plain(path.to_str().unwrap(), 2.0, 2.0, 30),
            [241, 223, 218],
        );

        let centre = target.pixel(17, 17).unwrap();
        assert_eq!(centre.alpha(), 255);
        assert_eq!(
            (centre.red(), centre.green(), centre.blue()),
            (241, 223, 218)
        );
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn a_coloured_glyph_keeps_its_own_colour() {
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"><rect width="10" height="10" fill="#1e88e5"/></svg>"##;
        let path = env::temp_dir().join("wayrun-icon-notint.svg");
        fs::write(&path, svg).unwrap();

        let (mut cache, _queued) = test_cache();
        let mut target = Pixmap::new(34, 34).unwrap();
        deliver_tinted(&mut cache, path.to_str().unwrap(), 30, [241, 223, 218]);
        cache.draw_tinted(
            &mut target,
            plain(path.to_str().unwrap(), 2.0, 2.0, 30),
            [241, 223, 218],
        );

        let centre = target.pixel(17, 17).unwrap();
        assert_eq!(
            (centre.red(), centre.green(), centre.blue()),
            (0x1e, 0x88, 0xe5)
        );
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn an_unreadable_icon_draws_nothing_rather_than_failing() {
        let (mut cache, queued) = test_cache();
        let mut target = Pixmap::new(30, 30).unwrap();
        deliver(&mut cache, "/nonexistent/icon.png", 30);

        cache.draw(&mut target, plain("/nonexistent/icon.png", 0.0, 0.0, 30));
        assert!(target.pixels().iter().all(|p| p.alpha() == 0));
        assert!(
            queued.try_recv().is_err(),
            "a cached miss is never asked for again"
        );
    }

    #[test]
    fn a_missing_icon_is_asked_for_once_and_drawn_when_it_arrives() {
        let path = red_png("wayrun-icon-late.png");
        let path = path.to_str().unwrap().to_string();
        let (mut cache, queued) = test_cache();
        let mut target = Pixmap::new(34, 34).unwrap();

        cache.draw(&mut target, plain(&path, 2.0, 2.0, 30));
        assert!(
            target.pixels().iter().all(|p| p.alpha() == 0),
            "nothing yet"
        );
        let (generation, key) = queued.try_recv().expect("the frame asks the worker");
        assert_eq!(key.path, path);
        assert_eq!(
            key.variant,
            Variant {
                size: 30,
                shape: IconShape::Square,
                tint: None
            }
        );

        // the same miss must not queue the decode twice
        cache.draw(&mut target, plain(&path, 2.0, 2.0, 30));
        assert!(queued.try_recv().is_err());

        cache.insert(generation, key, render(&path, 30));
        cache.draw(&mut target, plain(&path, 2.0, 2.0, 30));
        assert_eq!(target.pixel(17, 17).unwrap().alpha(), 255);

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn a_late_icon_forgets_the_cached_miss() {
        let path = "/nonexistent/icon.png";
        let (mut cache, queued) = test_cache();
        let mut target = Pixmap::new(30, 30).unwrap();

        cache.draw(&mut target, plain(path, 0.0, 0.0, 30));
        let (generation, key) = queued.try_recv().expect("the frame asks the worker");
        cache.insert(generation, key, None);
        cache.draw(&mut target, plain(path, 0.0, 0.0, 30));
        assert!(
            queued.try_recv().is_err(),
            "a cached miss is not asked for again"
        );

        cache.forget(path);
        cache.draw(&mut target, plain(path, 0.0, 0.0, 30));
        assert!(
            queued.try_recv().is_ok(),
            "the file that just appeared is asked for"
        );
    }

    #[test]
    fn a_result_from_a_cleared_generation_is_dropped() {
        let path = red_png("wayrun-icon-cleared.png");
        let path = path.to_str().unwrap().to_string();
        let (mut cache, queued) = test_cache();
        let mut target = Pixmap::new(34, 34).unwrap();

        cache.draw(&mut target, plain(&path, 2.0, 2.0, 30));
        let (generation, key) = queued.try_recv().unwrap();
        cache.clear();
        cache.insert(generation, key, render(&path, 30));

        cache.draw(&mut target, plain(&path, 2.0, 2.0, 30));
        assert!(
            target.pixels().iter().all(|p| p.alpha() == 0),
            "a dismissed show's icon stays out"
        );
        assert!(queued.try_recv().is_ok(), "the cleared miss asks again");

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn every_bundled_glyph_renders() {
        let (mut cache, _queued) = test_cache();
        let mut checked = 0;
        for (name, _) in builtin::GLYPHS {
            let path = format!("builtin:{name}");
            let mut target = Pixmap::new(64, 64).unwrap();
            deliver(&mut cache, &path, 64);
            cache.draw(&mut target, plain(&path, 0.0, 0.0, 64));
            assert!(
                target.pixels().iter().any(|p| p.alpha() > 0),
                "{path} rendered empty"
            );
            checked += 1;
        }
        assert_eq!(
            checked,
            wayrun_core::wire::BUILTIN_GLYPHS.len(),
            "the compiled table and the wire vocabulary agree"
        );
    }
}
