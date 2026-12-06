use crate::game::Log;
use std::{
    io::{self, Write},
    time::{Duration, Instant},
};
use threejsc_host::overlay::OverlayCounter;

const WINDOW: Duration = Duration::from_secs(5);
const CAPACITY: usize = 2048;
const STAGES: [&str; 10] = [
    "js_callbacks",
    "overlay_style_layout",
    "overlay_paint",
    "overlay_bridge_upload",
    "gpu_decode_encode_submit",
    "surface_acquire",
    "present",
    "gpu_wait_readback",
    "frame",
    "frame_interval",
];

#[derive(Default, Clone, Copy)]
pub struct GameTimes {
    pub js: Duration,
    pub layout: Duration,
    pub paint: Duration,
    pub bridge: Duration,
}

#[derive(Default)]
pub struct RenderTimes {
    pub upload: Duration,
    pub gpu: Duration,
    pub acquire: Duration,
    pub present: Duration,
    pub wait: Duration,
}

pub fn measure<T>(time: Option<&mut Duration>, run: impl FnOnce() -> T) -> T {
    let Some(time) = time else { return run() };
    let start = Instant::now();
    let result = run();
    *time += start.elapsed();
    result
}

pub struct FrameStats {
    log: Log,
    frames: Vec<[Duration; 9]>,
    intervals: Vec<Duration>,
    sorted: Vec<Duration>,
    first: Option<Instant>,
    last: Option<Instant>,
    overlay: OverlayCounter,
}

impl FrameStats {
    pub fn new(log: &Log, overlay: OverlayCounter) -> Option<Self> {
        log.borrow().as_ref()?;
        Some(Self {
            overlay,
            log: log.clone(),
            frames: Vec::with_capacity(CAPACITY),
            intervals: Vec::with_capacity(CAPACITY),
            sorted: Vec::with_capacity(CAPACITY),
            first: None,
            last: None,
        })
    }

    pub fn record(
        &mut self,
        started: Instant,
        wall: Duration,
        game: GameTimes,
        render: RenderTimes,
    ) -> io::Result<()> {
        let first = *self.first.get_or_insert(started);
        if let Some(last) = self.last.replace(started) {
            self.intervals.push(started.duration_since(last));
        }
        self.frames.push([
            game.js,
            game.layout,
            game.paint,
            game.bridge + render.upload,
            render.gpu,
            render.acquire,
            render.present,
            render.wait,
            wall,
        ]);
        if started.duration_since(first) >= WINDOW || self.frames.len() == CAPACITY {
            self.flush()?;
        }
        Ok(())
    }

    pub fn flush(&mut self) -> io::Result<()> {
        if self.frames.is_empty() {
            return Ok(());
        }
        let log = self.log.clone();
        let mut log = log.borrow_mut();
        if let Some(file) = log.as_mut() {
            self.write_block(file)?;
        }
        self.frames.clear();
        self.intervals.clear();
        self.first = None;
        Ok(())
    }

    fn write_block(&mut self, mut out: impl Write) -> io::Result<()> {
        let seconds = self.intervals.iter().sum::<Duration>().as_secs_f64();
        let fps = if seconds > 0.0 {
            format!("{:.1}", self.intervals.len() as f64 / seconds)
        } else {
            "n/a".into()
        };
        writeln!(
            out,
            "frame stats: {} frames, {fps} fps (wall ms p50/p95/max)",
            self.frames.len()
        )?;
        for (index, stage) in STAGES.iter().enumerate() {
            self.sorted.clear();
            if index == 9 {
                self.sorted.extend_from_slice(&self.intervals);
            } else {
                self.sorted
                    .extend(self.frames.iter().map(|frame| frame[index]));
            }
            if let Some([p50, p95, max]) = percentiles(&mut self.sorted) {
                writeln!(out, "  {stage}: {p50:.3}/{p95:.3}/{max:.3}")?;
            } else {
                writeln!(out, "  {stage}: n/a")?;
            }
        }
        // Submits run on game order while blocks write on render-completion order, so a block can count
        // a submit whose frame the next block records; the totals stay exact over the run, which is what this line reports.
        let [full, patched] = self.overlay.take();
        writeln!(out, "  overlay frames: {full} full, {patched} patched")
    }
}

impl Drop for FrameStats {
    fn drop(&mut self) {
        let _ = self.flush();
    }
}

fn percentiles(samples: &mut [Duration]) -> Option<[f64; 3]> {
    if samples.is_empty() {
        return None;
    }
    samples.sort_unstable();
    Some(
        [50, 95, 100]
            .map(|p| samples[(samples.len() * p).div_ceil(100) - 1].as_secs_f64() * 1000.0),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::RefCell, fs::File, rc::Rc};

    #[test]
    fn uses_nearest_rank_and_handles_empty_samples() {
        let mut samples = std::array::from_fn::<_, 20, _>(|i| Duration::from_millis(20 - i as u64));
        assert_eq!(percentiles(&mut samples), Some([10.0, 19.0, 20.0]));
        assert_eq!(percentiles(&mut []), None);
    }

    #[test]
    fn flushes_windows_and_preserves_the_boundary_interval() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("frame.log");
        assert!(FrameStats::new(&Rc::new(RefCell::new(None)), OverlayCounter::default()).is_none());
        let log = Rc::new(RefCell::new(Some(File::create(&path)?)));
        let mut stats = FrameStats::new(&log, OverlayCounter::default()).unwrap();
        let start = Instant::now();
        for (offset, wall) in [(Duration::ZERO, 10), (WINDOW, 20), (WINDOW * 2, 30)] {
            stats.record(
                start + offset,
                Duration::from_millis(wall),
                GameTimes::default(),
                RenderTimes::default(),
            )?;
        }
        assert_eq!(
            std::fs::read_to_string(&path)?
                .matches("frame stats: ")
                .count(),
            1
        );
        stats.flush()?;
        stats.flush()?;
        let output = std::fs::read_to_string(path)?;
        assert!(output.contains("2 frames, 0.2 fps"));
        assert!(output.contains("frame: 10.000/20.000/20.000"));
        assert!(output.contains("1 frames, 0.2 fps"));
        assert_eq!(
            output
                .matches("frame_interval: 5000.000/5000.000/5000.000")
                .count(),
            2
        );
        assert_eq!(output.matches("frame stats: ").count(), 2);
        Ok(())
    }
}
