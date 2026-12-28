//! Changing the worn figure while the frame loop draws the one before.

use std::panic::AssertUnwindSafe;
use std::sync::mpsc::{channel, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Weak};
use std::time::Instant;

use crate::relay::Relay;
use crate::render::Tailor;
use crate::{dressed, fetch, Fetched, Puppet};

/// A picked appearance on its way: its place in the catalog, its id and when it was picked.
struct Picking {
    index: usize,
    id: String,
    picked: Instant,
    coming: Receiver<Result<Puppet, String>>,
    /// Gone with the pick, so the dresser knows to pass it over.
    _wanted: Arc<()>,
}

enum Work {
    Dress { fetched: Fetched, id: String, wanted: Weak<()>, to: Sender<Result<Puppet, String>> },
    TakeOff(Puppet),
}

/// Dresses picked figures and lets go of worn ones on a thread of its own, one at a time.
pub struct Wardrobe {
    picking: Option<Picking>,
    /// A fetch holds it weakly, so no wait for a server keeps the dresser from ending.
    work: Option<Arc<Sender<Work>>>,
    dresser: Option<std::thread::JoinHandle<()>>,
}

fn dresser(tailor: &Tailor, works: Receiver<Work>) {
    for work in works {
        match work {
            Work::Dress { fetched, id, wanted, to } if wanted.strong_count() > 0 => {
                let _ = to.send(dressed(fetched, &id, tailor));
            }
            Work::Dress { .. } => {}
            Work::TakeOff(puppet) => drop(puppet),
        }
    }
}

impl Wardrobe {
    pub fn new(tailor: Arc<Tailor>) -> Wardrobe {
        let (work, works) = channel();
        Wardrobe { picking: None, work: Some(Arc::new(work)), dresser: Some(std::thread::spawn(move || dresser(&tailor, works))) }
    }

    /// Fetches and dresses appearance `id`, the catalog's at `index`, in place of any pick still on its way.
    pub fn pick(&mut self, index: usize, id: &str, connect: impl FnOnce() -> Result<Relay, String> + Send + 'static) {
        let ((to, coming), wanted) = (channel(), Arc::new(()));
        let (work, still) = (Arc::downgrade(self.work.as_ref().unwrap()), Arc::downgrade(&wanted));
        self.picking = Some(Picking { index, id: id.to_owned(), picked: Instant::now(), coming, _wanted: wanted });
        let id = id.to_owned();
        std::thread::spawn(move || match std::panic::catch_unwind(AssertUnwindSafe(|| connect().and_then(|mut relay| fetch(&mut relay, &id)))).unwrap_or_else(|_| Err("its file panicked the reader".into())) {
            Ok(fetched) => drop(work.upgrade().map(|work| work.send(Work::Dress { fetched, id, wanted: still, to }))),
            Err(error) => drop(to.send(Err(error))),
        });
    }

    /// The pick that has come, by its place in the catalog, or why it cannot be shown.
    pub fn arrived(&mut self) -> Option<(usize, Result<Puppet, String>)> {
        let come = match self.picking.as_ref()?.coming.try_recv() {
            Err(TryRecvError::Empty) => return None,
            come => come,
        };
        let Picking { index, id, picked, .. } = self.picking.take()?;
        let come = come.unwrap_or_else(|_| panic!("dressing appearance {id} panicked"));
        match &come {
            Ok(_) => tracing::info!("appearance {id} shown {:.2} s after its pick", picked.elapsed().as_secs_f64()),
            Err(error) => tracing::warn!("appearance {id} not shown: {error}"),
        }
        Some((index, come))
    }

    /// Lets go of a figure no longer drawn.
    pub fn take_off(&self, puppet: Puppet) {
        // Waited for on the thread that draws, which resets the same fence for a later frame.
        puppet.drawn.settled();
        assert!(self.work.as_ref().unwrap().send(Work::TakeOff(puppet)).is_ok(), "the dresser panicked");
    }
}

impl Drop for Wardrobe {
    fn drop(&mut self) {
        (self.picking, self.work) = (None, None);
        let _ = self.dresser.take().unwrap().join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::{eye_projection, Renderer};
    use crate::vulkan::Gpu;
    use glam::{Mat4, Vec3};
    use std::rc::Rc;

    /// A work to dress the catalog's figure for whoever holds `wanted`, and where it comes.
    fn work(relay: &mut Relay, wanted: Weak<()>) -> (Work, Receiver<Result<Puppet, String>>) {
        let (to, coming) = channel();
        (Work::Dress { fetched: fetch(relay, "a").unwrap(), id: "a".into(), wanted, to }, coming)
    }

    #[test]
    fn a_figure_no_longer_wanted_is_not_dressed() {
        let cache = std::env::temp_dir().join(format!("voice-vr-unwanted-{}", std::process::id()));
        let renderer = Renderer::new(Rc::new(Gpu::new(None).unwrap()), [32; 2], 1.0).unwrap();
        let (unwanted, coming) = work(&mut crate::tests::republished(&cache).1, Weak::new());
        let (sender, works) = channel();
        sender.send(unwanted).unwrap();
        drop(sender);
        dresser(&renderer.tailor, works);
        assert!(coming.recv().is_err());
        std::fs::remove_dir_all(&cache).unwrap();
    }

    #[test]
    fn a_figure_is_freed_by_the_dresser_which_ends_with_the_wardrobe() {
        let cache = std::env::temp_dir().join(format!("voice-vr-taken-off-{}", std::process::id()));
        let gpu = Rc::new(Gpu::new(None).unwrap());
        let renderer = Renderer::new(gpu.clone(), [32; 2], 1.0).unwrap();
        let mut relay = crate::tests::republished(&cache).1;
        let puppet = crate::load(&mut relay, "a", &renderer, &Default::default()).unwrap();
        let wardrobe = Wardrobe::new(renderer.tailor.clone());
        let wanted = Arc::new(());
        let (dress, coming) = work(&mut relay, Arc::downgrade(&wanted));
        let busy = renderer.tailor.busy();
        assert!(wardrobe.work.as_ref().unwrap().send(dress).is_ok());
        let held = gpu.allocations();
        wardrobe.take_off(puppet);
        assert_eq!(gpu.allocations(), held, "not freed by the thread that draws");
        drop(busy);
        drop(wardrobe);
        assert!(coming.try_recv().is_ok(), "the dresser ended before the wardrobe did");
        std::fs::remove_dir_all(&cache).unwrap();
    }

    #[test]
    fn a_file_that_panics_the_reader_is_a_pick_that_cannot_be_shown() {
        let renderer = Renderer::new(Rc::new(Gpu::new(None).unwrap()), [32; 2], 1.0).unwrap();
        let mut wardrobe = Wardrobe::new(renderer.tailor.clone());
        wardrobe.pick(2, "a", || panic!("a file nobody can read"));
        let (index, arrived) = loop {
            if let Some(arrived) = wardrobe.arrived() {
                break arrived;
            }
            std::thread::yield_now();
        };
        assert!(index == 2 && arrived.is_err());
    }

    #[test]
    fn the_worn_figure_is_drawn_while_the_next_is_fetched_and_dressed_and_leaves_nothing_behind() {
        let cache = std::env::temp_dir().join(format!("voice-vr-wardrobe-{}", std::process::id()));
        let gpu = Rc::new(Gpu::new(None).unwrap());
        let mut renderer = Renderer::new(gpu.clone(), [32; 2], 1.0).unwrap();
        let tailor = renderer.tailor.clone();
        let mut wardrobe = Wardrobe::new(tailor.clone());
        let relay = || crate::tests::republished(&cache).1;
        let mut puppet = crate::load(&mut relay(), "a", &renderer, &Default::default()).unwrap();
        let mut draw = |puppet: &Puppet| {
            renderer.render(&puppet.drawn, [Some(eye_projection(Vec3::new(0.0, 0.0, 0.4), 0.2, 0.2).unwrap()); 2], Mat4::IDENTITY, 32).unwrap().drawn().unwrap();
        };
        draw(&puppet);
        let worn = gpu.allocations();
        for _ in 0..3 {
            let busy = tailor.busy();
            let replaced = relay();
            wardrobe.pick(3, "a", move || Ok(replaced));
            let (open, gate) = channel::<()>();
            let relay = relay();
            wardrobe.pick(4, "a", move || {
                gate.recv().unwrap();
                Ok(relay)
            });
            for turn in 0..20 {
                assert!(wardrobe.arrived().is_none(), "nothing has come yet");
                draw(&puppet);
                if turn == 10 {
                    open.send(()).unwrap();
                }
            }
            drop(busy);
            let (index, arrived) = loop {
                if let Some(arrived) = wardrobe.arrived() {
                    break arrived;
                }
                draw(&puppet);
            };
            assert_eq!(index, 4, "the pick it replaced does not come");
            wardrobe.take_off(std::mem::replace(&mut puppet, arrived.unwrap()));
            draw(&puppet);
        }
        drop(wardrobe);
        assert_eq!(gpu.allocations(), worn);
        std::fs::remove_dir_all(&cache).unwrap();
    }
}
