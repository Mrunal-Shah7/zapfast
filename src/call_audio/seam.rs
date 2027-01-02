//! The app's own microphone and speaker in place of this machine's devices.
//!
//! On Android the app opens the phone's audio itself: only it can choose the earpiece, a headset
//! or the phone's own echo canceller. It installs a seam before the worker starts, and a call's
//! [`super::AudioInput`] and [`super::AudioOutput`] are then the two ends of it: no device is
//! listed or opened. The app's audio threads only copy frames in and out; echo cancellation runs
//! on a thread of the seam's own. The desktop never installs one.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};

use super::chain::ChainSettings;
use super::echo::{CHUNK, Canceller, Delay, FarEnd, Tap};
use super::{FRAME_SAMPLES, Offered, RATE, SPEAKER_QUEUE, offer};
use crate::audio::Monitor;

/// Frames the app's side may leave waiting; a full queue lets its oldest go.
const QUEUED: usize = 4;
/// Microphone frames the engine may leave waiting, as with a device.
const ENGINE_QUEUE: usize = 4;

static INSTALLED: OnceLock<Arc<CallAudioSeam>> = OnceLock::new();

/// The seam calls use, if the app has installed one.
pub fn installed() -> Option<Arc<CallAudioSeam>> {
    #[cfg(test)]
    if let Some(seam) = tests::ON_THIS_THREAD.with_borrow(Clone::clone) {
        return Some(seam);
    }
    INSTALLED.get().cloned()
}

/// The app's ends of a call's audio. Frames are [`FRAME_SAMPLES`] at [`RATE`], mono.
pub struct CallAudioSeam {
    shared: Arc<Shared>,
}

struct Shared {
    state: Mutex<State>,
    /// Told of a microphone frame, and of the end.
    wake: Condvar,
    /// From a played frame until it is heard, as the app last said.
    delay_ms: Arc<AtomicU32>,
}

#[derive(Default)]
struct State {
    /// The last registration's number.
    last: u64,
    input: Option<Input>,
    output: Option<Output>,
    microphone: VecDeque<Vec<i16>>,
    played: VecDeque<Vec<i16>>,
    effects: Effects,
    stopped: bool,
}

/// The engine's microphone end of the current call.
struct Input {
    id: u64,
    engine: async_channel::Sender<Vec<i16>>,
    drain: async_channel::Receiver<Vec<i16>>,
}

/// The engine's speaker end of the current call, and what of it does not fill a frame yet.
struct Output {
    id: u64,
    engine: async_channel::Receiver<Vec<i16>>,
    waiting: VecDeque<i16>,
}

/// The stages the phone runs itself, which the core then leaves out.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Effects {
    echo: bool,
    noise: bool,
    gain: bool,
}

impl Effects {
    fn settings(self) -> ChainSettings {
        ChainSettings {
            echo_canceller: !self.echo,
            noise_suppression: !self.noise,
            gain_control: !self.gain,
            ..ChainSettings::call()
        }
    }
}

/// One end of a call, held by it: dropping it takes the end away from the app.
pub(super) struct Registration {
    shared: Arc<Shared>,
    id: u64,
}

impl Drop for Registration {
    fn drop(&mut self) {
        let mut state = self.shared.lock();
        if state
            .input
            .as_ref()
            .is_some_and(|input| input.id == self.id)
        {
            state.input = None;
            state.microphone.clear();
            state.played.clear();
        }
        if state
            .output
            .as_ref()
            .is_some_and(|output| output.id == self.id)
        {
            state.output = None;
        }
    }
}

impl Shared {
    /// Held only to move frames, never while sound is processed.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The next microphone frame of a call, with everything played since the one before; `None`
    /// at the end.
    fn next(&self) -> Option<Work> {
        let mut state = self.lock();
        loop {
            if state.stopped {
                return None;
            }
            if let Some(frame) = state.microphone.pop_front()
                && let Some(input) = &state.input
            {
                return Some(Work {
                    call: input.id,
                    frame,
                    engine: input.engine.clone(),
                    drain: input.drain.clone(),
                    effects: state.effects,
                    played: state.played.drain(..).collect(),
                });
            }
            state = self
                .wake
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

impl CallAudioSeam {
    /// Installs the seam for this process, before any call; a second time gives the same one.
    pub fn install() -> Arc<Self> {
        Self::install_in(&INSTALLED)
    }

    fn install_in(place: &OnceLock<Arc<Self>>) -> Arc<Self> {
        Arc::clone(place.get_or_init(Self::new))
    }

    fn new() -> Arc<Self> {
        let shared = Arc::new(Shared {
            state: Mutex::default(),
            wake: Condvar::new(),
            delay_ms: Arc::default(),
        });
        let processing = Arc::clone(&shared);
        if let Err(error) = std::thread::Builder::new()
            .name("zapfast-call-audio".to_owned())
            .spawn(move || process(&processing))
        {
            log::error!("[CALL] the audio thread could not start: {error}");
        }
        Arc::new(Self { shared })
    }

    /// Takes a frame from the phone's microphone. A short one is filled up with silence.
    pub fn push_mic(&self, frame: &[i16]) {
        let mut state = self.shared.lock();
        if state.input.is_none() {
            return;
        }
        queue(&mut state.microphone, whole(frame));
        drop(state);
        self.shared.wake.notify_one();
    }

    /// The next frame for the phone's speaker: silence when the peer's voice has not arrived.
    pub fn pull_speaker(&self) -> Vec<i16> {
        let mut state = self.shared.lock();
        let Some(output) = &mut state.output else {
            return vec![0; FRAME_SAMPLES];
        };
        while let Ok(slice) = output.engine.try_recv() {
            output.waiting.extend(slice);
        }
        let most = SPEAKER_QUEUE * FRAME_SAMPLES;
        if output.waiting.len() > most {
            let late = output.waiting.len() - most;
            output.waiting.drain(..late);
        }
        if output.waiting.len() < FRAME_SAMPLES {
            return vec![0; FRAME_SAMPLES];
        }
        output.waiting.drain(..FRAME_SAMPLES).collect()
    }

    /// Says what was handed to the phone's speaker, and in how many milliseconds it is heard: the
    /// echo canceller's reference.
    pub fn played(&self, frame: &[i16], delay_ms: u32) {
        self.shared.delay_ms.store(delay_ms, Ordering::Relaxed);
        let mut state = self.shared.lock();
        if state.input.is_some() {
            queue(&mut state.played, whole(frame));
        }
    }

    /// Says which stages the phone runs itself; the core leaves those out from the next frame on.
    pub fn set_effects(&self, phone_echo: bool, phone_noise: bool, phone_gain: bool) {
        self.shared.lock().effects = Effects {
            echo: phone_echo,
            noise: phone_noise,
            gain: phone_gain,
        };
    }

    /// The microphone end for a call that starts, in place of any other's.
    pub(super) fn input(&self) -> (Registration, async_channel::Receiver<Vec<i16>>) {
        let (engine, frames) = async_channel::bounded(ENGINE_QUEUE);
        let mut state = self.shared.lock();
        state.last += 1;
        let id = state.last;
        state.microphone.clear();
        state.played.clear();
        state.input = Some(Input {
            id,
            engine,
            drain: frames.clone(),
        });
        (self.registration(id), frames)
    }

    /// The speaker end for a call that starts, in place of any other's.
    pub(super) fn output(&self) -> (Registration, async_channel::Sender<Vec<i16>>) {
        // The engine hands over slices of a frame, and drops what does not fit.
        let (frames, engine) = async_channel::bounded(SPEAKER_QUEUE * 3);
        let mut state = self.shared.lock();
        state.last += 1;
        let id = state.last;
        state.output = Some(Output {
            id,
            engine,
            waiting: VecDeque::new(),
        });
        (self.registration(id), frames)
    }

    fn registration(&self, id: u64) -> Registration {
        Registration {
            shared: Arc::clone(&self.shared),
            id,
        }
    }
}

impl Drop for CallAudioSeam {
    fn drop(&mut self) {
        self.shared.lock().stopped = true;
        self.shared.wake.notify_one();
    }
}

fn queue(frames: &mut VecDeque<Vec<i16>>, frame: Vec<i16>) {
    if frames.len() == QUEUED {
        frames.pop_front();
    }
    frames.push_back(frame);
}

fn whole(frame: &[i16]) -> Vec<i16> {
    let mut whole = frame[..frame.len().min(FRAME_SAMPLES)].to_vec();
    whole.resize(FRAME_SAMPLES, 0);
    whole
}

struct Work {
    call: u64,
    frame: Vec<i16>,
    engine: async_channel::Sender<Vec<i16>>,
    drain: async_channel::Receiver<Vec<i16>>,
    effects: Effects,
    played: Vec<Vec<i16>>,
}

/// The seam's own thread: a canceller for each call, fed in step with the microphone.
fn process(shared: &Shared) {
    let mut voice: Option<Voice> = None;
    while let Some(work) = shared.next() {
        let voice = match &mut voice {
            Some(voice) if voice.call == work.call => voice,
            other => other.insert(Voice::new(&work, &shared.delay_ms)),
        };
        if voice.effects != work.effects {
            voice.effects = work.effects;
            voice.canceller.replace_chain(&work.effects.settings());
        }
        let clean = voice.clean(&work.frame, &work.played);
        if offer(&work.engine, &work.drain, clean) == Offered::Closed {
            log::debug!("[CALL] the engine reads no microphone any more");
        }
    }
}

struct Voice {
    call: u64,
    effects: Effects,
    canceller: Canceller,
    tap: Tap,
    played: VecDeque<f32>,
}

impl Voice {
    fn new(work: &Work, delay_ms: &Arc<AtomicU32>) -> Self {
        let far_end = FarEnd::new();
        let mut tap = far_end.tap();
        tap.configure(RATE, 1);
        Self {
            call: work.call,
            effects: work.effects,
            canceller: Canceller::with(
                far_end,
                Delay::Told(Arc::clone(delay_ms)),
                &work.effects.settings(),
            ),
            tap,
            played: VecDeque::new(),
        }
    }

    /// Takes the echo of what was `played` out of `frame`. Both go in side by side, a chunk at a
    /// time, as a device's two streams would: a whole frame of one and then of the other would
    /// look to the canceller like a delay that keeps jumping.
    fn clean(&mut self, frame: &[i16], played: &[Vec<i16>]) -> Vec<i16> {
        self.played.extend(
            played
                .iter()
                .flatten()
                .map(|sample| f32::from(*sample) / f32::from(i16::MAX)),
        );
        let chunks = frame.len() / CHUNK;
        let references = self.played.len() / CHUNK;
        let mut out = Vec::with_capacity(frame.len());
        for (at, chunk) in frame.as_chunks::<CHUNK>().0.iter().enumerate() {
            let share = references * (at + 1) / chunks - references * at / chunks;
            let reference: Vec<f32> = self.played.drain(..share * CHUNK).collect();
            self.tap.rendered(&reference);
            let mut samples = chunk.map(|sample| f32::from(sample) / f32::from(i16::MAX));
            self.canceller.process(&mut samples);
            out.extend(
                samples.map(|sample| (sample.clamp(-1.0, 1.0) * f32::from(i16::MAX)) as i16),
            );
        }
        out
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::cell::RefCell;
    use std::time::{Duration, Instant};

    use super::super::{AudioInput, AudioOutput};
    use super::*;

    thread_local! {
        /// Stands for the installed seam on one test's thread, so that no other test sees it.
        pub(super) static ON_THIS_THREAD: RefCell<Option<Arc<CallAudioSeam>>> =
            const { RefCell::new(None) };
    }

    /// Installs a seam on this thread for as long as the guard lives.
    pub(crate) struct Here(pub(crate) Arc<CallAudioSeam>);

    impl Here {
        pub(crate) fn install() -> Self {
            let seam = CallAudioSeam::new();
            ON_THIS_THREAD.set(Some(Arc::clone(&seam)));
            Self(seam)
        }
    }

    impl Drop for Here {
        fn drop(&mut self) {
            ON_THIS_THREAD.set(None);
        }
    }

    fn tone(frames: usize, hertz: f32, level: f32) -> Vec<Vec<i16>> {
        let sample = |at: usize| {
            let turn = at as f32 * hertz / RATE as f32;
            (level * f32::from(i16::MAX) * (turn * std::f32::consts::TAU).sin()) as i16
        };
        (0..frames)
            .map(|frame| {
                (0..FRAME_SAMPLES)
                    .map(|at| sample(frame * FRAME_SAMPLES + at))
                    .collect()
            })
            .collect()
    }

    /// In frames, as the phone hands them over.
    fn frames(signal: &[f32]) -> Vec<Vec<i16>> {
        signal
            .as_chunks::<FRAME_SAMPLES>()
            .0
            .iter()
            .map(|frame| {
                frame
                    .iter()
                    .map(|sample| (sample.clamp(-1.0, 1.0) * f32::from(i16::MAX)) as i16)
                    .collect()
            })
            .collect()
    }

    fn energy(frames: &[Vec<i16>]) -> f64 {
        frames
            .iter()
            .flatten()
            .map(|sample| f64::from(*sample) * f64::from(*sample))
            .sum()
    }

    fn heard(engine: &async_channel::Receiver<Vec<i16>>) -> Vec<i16> {
        let started = Instant::now();
        loop {
            if let Ok(frame) = engine.try_recv() {
                return frame;
            }
            assert!(started.elapsed() < Duration::from_secs(10), "no frame came");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Runs `microphone` through a call's microphone end, one frame at a time.
    fn through(
        seam: &CallAudioSeam,
        microphone: &[Vec<i16>],
        played: Option<&[Vec<i16>]>,
    ) -> Vec<Vec<i16>> {
        let (_end, engine) = seam.input();
        microphone
            .iter()
            .enumerate()
            .map(|(at, frame)| {
                if let Some(played) = played {
                    seam.played(&played[at], 0);
                }
                seam.push_mic(frame);
                heard(&engine)
            })
            .collect()
    }

    #[test]
    fn seam_frames_reach_the_engine_and_back() {
        let seam = CallAudioSeam::new();
        seam.set_effects(true, true, true);
        let said = tone(20, 440.0, 0.3);
        let got = through(&seam, &said, None);
        let kept = energy(&got[5..]) / energy(&said[5..]);
        assert!((0.8..1.2).contains(&kept), "kept {kept}");
        let (_end, engine) = seam.output();
        let peer = tone(2, 300.0, 0.5);
        for slice in peer.concat().chunks(320) {
            engine.try_send(slice.to_vec()).expect("it has room");
        }
        assert_eq!(seam.pull_speaker(), peer[0]);
        assert_eq!(seam.pull_speaker(), peer[1]);
        assert_eq!(seam.pull_speaker(), vec![0; FRAME_SAMPLES], "then silence");
    }

    /// Half a frame waits for its other half: it is not torn apart by silence.
    #[test]
    fn a_part_of_a_frame_waits() {
        let seam = CallAudioSeam::new();
        let (_end, engine) = seam.output();
        engine.try_send(vec![5; 320]).expect("room");
        assert_eq!(seam.pull_speaker(), vec![0; FRAME_SAMPLES]);
        engine.try_send(vec![5; 640]).expect("room");
        assert_eq!(seam.pull_speaker(), vec![5; FRAME_SAMPLES]);
    }

    #[test]
    fn seam_pads_and_cuts_frames() {
        assert_eq!(whole(&[3; 10])[..11], [3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 0]);
        assert_eq!(whole(&[3; 10]).len(), FRAME_SAMPLES);
        assert_eq!(whole(&[3; 2_000]), vec![3; FRAME_SAMPLES]);
    }

    #[test]
    fn seam_drops_frames_with_no_call() {
        let seam = CallAudioSeam::new();
        seam.push_mic(&[1; FRAME_SAMPLES]);
        seam.played(&[1; FRAME_SAMPLES], 10);
        let state = seam.shared.lock();
        assert!(state.microphone.is_empty() && state.played.is_empty());
        drop(state);
        assert_eq!(seam.pull_speaker(), vec![0; FRAME_SAMPLES]);
    }

    /// The engine reads nothing and the app goes on: neither end waits, and the newest is kept.
    #[test]
    fn seam_methods_never_wait_on_a_full_queue() {
        let seam = CallAudioSeam::new();
        let (_input, engine) = seam.input();
        let (_output, _speaker) = seam.output();
        let started = Instant::now();
        for _ in 0..200 {
            seam.push_mic(&[1; FRAME_SAMPLES]);
            seam.played(&[1; FRAME_SAMPLES], 10);
            seam.pull_speaker();
        }
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(seam.shared.lock().microphone.len() <= QUEUED);
        assert!(engine.len() <= ENGINE_QUEUE);
    }

    #[test]
    fn seam_install_twice_keeps_the_first() {
        let place = OnceLock::new();
        let first = CallAudioSeam::install_in(&place);
        assert!(Arc::ptr_eq(&first, &CallAudioSeam::install_in(&place)));
    }

    /// What the speaker plays comes back in the microphone: with the app's word of it, it is
    /// taken out, as well as with a device's own streams. The 60 ms are a phone's way from the
    /// speaker's buffer to the microphone; under about 20 ms the canceller finds no echo, here as
    /// there.
    #[test]
    fn seam_far_end_feeds_the_canceller() {
        use super::super::echo::tests::{room, speech};
        let far = speech(12.0, 7, 120.0);
        let echo = frames(&room(&far, 60 * RATE as usize / 1000));
        let seam = CallAudioSeam::new();
        seam.set_effects(false, true, true);
        let got = through(&seam, &echo, Some(&frames(&far)));
        let tail = got.len() - 66;
        let less = 10.0 * (energy(&echo[tail..]) / energy(&got[tail..]).max(1.0)).log10();
        assert!(less > 20.0, "the echo is reduced by {less:.1} dB");
    }

    /// Each stage the phone runs is left out here; the high-pass filter stays.
    #[test]
    fn seam_effects_turn_stages_off() {
        let on = Effects::default().settings();
        assert!(on.echo_canceller && on.noise_suppression && on.gain_control);
        let seam = CallAudioSeam::new();
        seam.set_effects(true, true, true);
        assert_eq!(
            seam.shared.lock().effects,
            Effects {
                echo: true,
                noise: true,
                gain: true
            }
        );
        let off = seam.shared.lock().effects.settings();
        assert!(!off.echo_canceller && !off.noise_suppression && !off.gain_control);
        // A call that has started follows a change, and a steady offset still goes.
        let (_end, engine) = seam.input();
        let mut last = Vec::new();
        for at in 0..20 {
            seam.set_effects(at < 10, true, true);
            seam.push_mic(&[8_000; FRAME_SAMPLES]);
            last = heard(&engine);
        }
        assert!(last.iter().all(|sample| sample.abs() < 800), "{}", last[0]);
    }

    #[test]
    fn seam_unregisters_when_the_call_ends() {
        let seam = CallAudioSeam::new();
        let (input, engine) = seam.input();
        let (output, _speaker) = seam.output();
        // Another call has taken its place before the first is dropped.
        let (_next, next_engine) = seam.input();
        drop(input);
        seam.push_mic(&[1; FRAME_SAMPLES]);
        heard(&next_engine);
        assert!(engine.is_closed() || engine.is_empty());
        drop(output);
        assert!(seam.shared.lock().output.is_none());
    }

    /// A call's two ends open no device and need no runtime of their own.
    #[tokio::test]
    async fn a_calls_ends_are_the_seams() {
        let here = Here::install();
        let far_end = FarEnd::new();
        let (mut input, frames) = AudioInput::spawn(Some("a device".to_owned()), &far_end);
        let (output, peer) = AudioOutput::spawn(None, &far_end);
        here.0.set_effects(true, true, true);
        here.0.push_mic(&[1; FRAME_SAMPLES]);
        assert_eq!(heard(&frames).len(), FRAME_SAMPLES);
        peer.try_send(vec![9; FRAME_SAMPLES]).expect("room");
        assert_eq!(here.0.pull_speaker(), vec![9; FRAME_SAMPLES]);
        assert_eq!(input.opens.load(Ordering::Relaxed), 0);
        assert_eq!(output.opens.load(Ordering::Relaxed), 0);
        input.stop();
        assert!(here.0.shared.lock().input.is_none());
        drop(output);
        assert!(here.0.shared.lock().output.is_none());
    }
}
