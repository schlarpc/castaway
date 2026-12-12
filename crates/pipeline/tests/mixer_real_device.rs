//! Does the mixer drain a 44.1 kHz source in real time against a *real* sound card?
//!
//! `mixer::tests::a_source_that_needs_resampling_is_drained_in_real_time` asks this with a
//! test device whose `frames_played` is derived from the wall clock — so that counter is
//! correct by construction, and the test is structurally unable to fail on it. This is the
//! same measurement with that assumption removed, which is the only difference between the
//! two and therefore the whole point of having both.
//!
//! ## Where this runs (#204)
//!
//! `checks.mixer-vm` — a nixosTest that boots `snd-dummy`, a kernel sound card whose
//! period wakeups come from an hrtimer, and runs this file with `--include-ignored`. See
//! `nix/mixer-vm-test.nix` for what a dummy card does and does not buy. It also runs
//! against whatever this box has: `cargo nextest run -p pipeline --run-ignored all -E
//! 'binary(mixer_real_device)'`.
//!
//! **The `#[ignore]` stays, and that is deliberate.** It was written as "hardware today"
//! and the header used to say it would come off when the VM landed. It must not:
//! `checks.test` builds in a sandbox with no session bus, no PipeWire and no card, so
//! without the attribute these two would be a pair of tests that can only fail there. The
//! attribute is what lets one file be dark in one check and the whole subject of another.
//!
//! Why #204 treats this as its headline rather than a nice-to-have: it is the only thing
//! in the tree that removes the correct-by-construction assumption underneath **every**
//! mixer pacing test, and the three live regressions in that blind spot (#174, #175,
//! #177) were all found by a person listening to the panel.
//!
//! The tone is at -80 dBFS. It has to be non-zero to prove samples are flowing, and it has
//! to be inaudible because the panel this runs on is usually playing something.

#![cfg(all(feature = "audio", feature = "audio-pipewire"))]
#![allow(clippy::unwrap_used)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use pipeline::audio_decode::PcmBlock;
use pipeline::audio_out::output_factory;
use pipeline::audio_select::{OutputSelection, OutputSelector};
use pipeline::mixer::{AudioMixer, MixTap, MixerCounters, CHANNELS, RATE};

/// A2DP's rate, and the one that needs conversion to the mix rate.
const SOURCE_RATE: u32 = 44_100;
/// One AAC frame, which is what an A2DP packet carries.
const BLOCK: usize = 1024;
/// Long enough to fill the budget and open the device, so what follows is steady state.
const WARMUP: Duration = Duration::from_millis(1500);
const WINDOW: Duration = Duration::from_millis(3000);
/// -80 dBFS. Audible to the assertion, not to the room.
const AMPLITUDE: f32 = 1e-4;
/// The share of its source's rate the mixer must accept, and — as its complement — how
/// much starvation the measurement can absorb before it stops being about the mixer at
/// all. One constant because the two are the same tolerance seen from either end (#337).
const ACCEPT_FLOOR: f64 = 0.97;

#[test]
#[ignore = "needs a real PipeWire sink"]
fn a_44_1k_source_is_drained_in_real_time_by_a_real_device() {
    let selector = OutputSelector::new(OutputSelection::SystemDefault);
    let mixer = AudioMixer::new(output_factory(selector));
    let passes = Arc::new(Passes::default());
    mixer.add_tap(Arc::clone(&passes) as Arc<dyn MixTap>);
    let mut input = mixer.input(pipeline::mixer::Backpressure::Pull);
    input.format(SOURCE_RATE, CHANNELS).unwrap();
    let block = PcmBlock {
        sample_rate: SOURCE_RATE,
        channels: CHANNELS,
        samples: vec![AMPLITUDE; BLOCK * usize::from(CHANNELS)],
        pts: Duration::ZERO,
    };

    let warm_until = Instant::now() + WARMUP;
    while Instant::now() < warm_until {
        input.write(&block).unwrap();
    }

    let before = mixer.counters();
    let passes_from = passes.len();
    let started = Instant::now();
    let mut accepted = 0u64;
    while started.elapsed() < WINDOW {
        input.write(&block).unwrap();
        accepted += BLOCK as u64;
    }
    let elapsed = started.elapsed();
    let window = mixer.counters().since(&before);

    let rate = accepted as f64 / elapsed.as_secs_f64();
    let share = rate / f64::from(SOURCE_RATE);
    println!(
        "accepted {rate:.0} frames/s of {SOURCE_RATE} ({:.1}%); {window:?}",
        share * 100.0
    );
    the_source_was_never_found_empty(&window);
    assert!(
        share > ACCEPT_FLOOR,
        "the input accepted {rate:.0} frames/s of a {SOURCE_RATE} Hz source ({:.1}%); \
         a live sender cannot be slowed down, so its queue fills at the difference and \
         then never drains again — a permanent drop rate and a permanent latency floor. {}",
        share * 100.0,
        starvation_accounting(&window, share),
    );
    invented_is_negligible(&window);
    emission_is_real_time(&passes.since(passes_from));
}

/// Fail unless the mixer always had something to take from this source (#337).
///
/// The premise the accept-rate assertion rests on, checked separately so a box that could
/// not keep a saturating loop fed says *that* rather than reporting a mixer defect. The
/// sibling test below has had this since it was written — its producer keeps a schedule,
/// so `offered` says whether it kept it — and the saturating loop has no schedule to keep,
/// which is why it went without one for so long.
///
/// `starved` is what separates the two, and it separates them cleanly, because the two
/// failures leave opposite marks on the ring. A mixer that will not drain leaves the ring
/// *full*: `write` blocks, the accept rate falls, and `starved` stays at zero — the reading
/// this assertion is for. A source that cannot keep up leaves it *empty*: the mixer's
/// backstop finds nothing mid-stream, and `starved` counts every frame of it.
///
/// The bound is the accept floor's own tolerance rather than a new number. Starvation is
/// time the mixer had no input to take, so it lands on the accept rate roughly
/// one-for-one; admitting more of it than the floor allows would let the premise pass a
/// measurement it had already explained.
///
/// Not hypothetical, and not only a CI concern: against this box's real PipeWire sink,
/// idle, two consecutive runs read 95.9% with `starved: 4320` and 98.4% with
/// `starved: 2400` — one either side of the floor, with the starvation tracking the
/// shortfall. The first used to fail as "the input accepted 42300 frames/s … a permanent
/// drop rate and a permanent latency floor", which is a diagnosis of the wrong component.
fn the_source_was_never_found_empty(window: &MixerCounters) {
    #[allow(clippy::cast_precision_loss)]
    let starved = window.starved as f64 / f64::from(RATE);
    let share = starved / WINDOW.as_secs_f64();
    assert!(
        share < 1.0 - ACCEPT_FLOOR,
        "the mixer found this source empty for {starved:.3}s of a {:.1}s window ({:.1}%), so \
         the box could not keep a saturating loop ahead of the mix and the accept rate below \
         measures that. This box cannot take this measurement; it is not a defect in the \
         mixer. {window:?}",
        WINDOW.as_secs_f64(),
        share * 100.0,
    );
}

/// How much of the shortfall the starvation this run counted can account for.
///
/// [`the_source_was_never_found_empty`] bounds starvation at the accept floor's own
/// complement and passes anything under it, on the reasoning that starvation lands on the
/// accept rate one-for-one. #340 is the reading that says it does not: on this box's real
/// PipeWire sink, idle, 1.67% starvation against a 3.3-point shortfall, and 2.67% against
/// 4.1 points. Both are inside the premise's bound, so the premise passed and the assertion
/// above is what failed — and what it said was "a permanent drop rate and a permanent
/// latency floor", which is the mixer's name on a box's failure, three times in four.
///
/// It is still the mixer's name to put there *if* the shortfall is unexplained. So the
/// message says which, with the arithmetic done: a reader who sees "1.7 of the 3.3 points"
/// knows to suspect the box before the mixer, and one who sees "0.0 of 3.3" knows not to.
///
/// Deliberately a sentence in a failure rather than a second threshold. What the residual
/// term is — a shared graph's scheduling noise, or one structural gap per run, which is
/// what the 2400 frames (exactly 50 ms) recurring across runs looks like — is the open
/// question in #340, and a bound tuned to excuse it is the thing that would stop anyone
/// answering it.
fn starvation_accounting(window: &MixerCounters, share: f64) -> String {
    #[allow(clippy::cast_precision_loss)]
    let starved = window.starved as f64 / f64::from(RATE);
    let starved_share = starved / WINDOW.as_secs_f64();
    let shortfall = 1.0 - share;
    format!(
        "The mixer found this source empty for {starved:.3}s of the window, which is {:.1} \
         of the {:.1} points missing and leaves {:.1} unaccounted for. {window:?}",
        starved_share * 100.0,
        shortfall * 100.0,
        (shortfall - starved_share) * 100.0,
    )
}

/// The share of the device's frames the mixer made up, asserted rather than inferred.
///
/// A saturating source cannot legitimately starve the mixer: it always has more, so every
/// frame counted here was invented at the floor against an input that was mid-stream and
/// had nothing to give. #175 is what that looks like at a third, and the reason this is a
/// *proportion* and not a duration is that the two tests which caught it first
/// (`ldac_decode`, `output_stream`) could only assert on how long a fixture took to play
/// — so they failed when the run was unlucky enough to push the span past a fixed band,
/// rather than in proportion to the defect.
fn invented_is_negligible(window: &MixerCounters) {
    let invented = window
        .invented()
        .expect("the mixer emitted nothing at all over the window");
    assert!(
        invented < 0.01,
        "{:.1}% of what the device was given was silence the mixer invented \
         ({} of {} frames). If the producer's own rate check above passed, the source \
         never ran out and this is the mixer failing to take what was there; if this \
         fires alone in a paced test, look at `starved` first — a parked producer \
         manufactures exactly this signature (#237)",
        invented * 100.0,
        window.starved,
        window.emitted,
    );
}

/// Every pass the mixer ran: when, and how many frames it handed the device.
#[derive(Default)]
struct Passes(Mutex<Vec<(Instant, usize)>>);

impl MixTap for Passes {
    fn mixed(&self, at: Instant, stereo: &[f32]) {
        self.0
            .lock()
            .unwrap()
            .push((at, stereo.len() / usize::from(CHANNELS)));
    }
}

impl Passes {
    fn len(&self) -> usize {
        self.0.lock().unwrap().len()
    }

    fn since(&self, from: usize) -> Vec<(Instant, usize)> {
        self.0.lock().unwrap()[from..].to_vec()
    }
}

/// The rate the mixer emitted at, as a share of [`RATE`]: the least-squares slope of the
/// frames it had handed the device against when it handed them.
///
/// Not frames-between-two-instants over the time between them, which is what this file
/// measured until #457 and what made the check flaky. The mixer does not emit smoothly. It
/// paces to the device's queue, so it hands over the audio in bursts (several passes at
/// nearly one instant, then a wait), and the real card and `snd-dummy` both take it in
/// 4096-frame periods. A window cut at two arbitrary instants counts whole bursts, and a
/// three-second window holds about 35 of them, so the reading moved in steps of about
/// 2.8% with the window's phase. Measured on the dev box's real card, the old figure read
/// 102.4% on most runs (the "+2.4% systematic offset" this file used to document as
/// window lead) and 93.7-93.8% when a burst slipped past the closing instant, 147456
/// against 135168 frames, exactly 36 against 33 periods. On the same runs this slope read
/// 100.01% and 99.96%. Over 33 runs, quiet and under a 10% CPU quota, it read
/// 99.90-100.19%.
///
/// A fit through every pass has no endpoint for a burst to fall either side of, so the
/// phase stops mattering. A device whose clock runs slow still shows as a slope below
/// one, which is the defect this measures (#175 read a third).
fn emission_slope(passes: &[(Instant, usize)]) -> Option<f64> {
    let t0 = passes.first()?.0;
    let (mut n, mut sx, mut sy, mut sxx, mut sxy, mut frames) = (0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
    for &(at, emitted) in passes {
        #[allow(clippy::cast_precision_loss)]
        {
            frames += emitted as f64;
        }
        let x = (at - t0).as_secs_f64();
        n += 1.0;
        sx += x;
        sy += frames;
        sxx += x * x;
        sxy += x * frames;
    }
    let spread = n * sxx - sx * sx;
    (spread > 0.0).then(|| (n * sxy - sx * sy) / spread / f64::from(RATE))
}

#[test]
fn the_emission_slope_ignores_where_the_window_cuts_a_burst() {
    // Synthetic, so it runs in every build: what the real device produces, bursts of
    // passes against 4096-frame periods, read from windows starting at every phase.
    let start = Instant::now();
    let period = Duration::from_secs_f64(4096.0 / f64::from(RATE));
    let bursty = |speed: f64, skip: usize| -> Vec<(Instant, usize)> {
        (skip..skip + 35)
            .flat_map(|burst| {
                let at = start + period.mul_f64(burst as f64 / speed);
                // Four passes a burst, microseconds apart, 1024 frames each.
                (0..4u32).map(move |k| (at + Duration::from_micros(u64::from(k) * 50), 1024))
            })
            .collect()
    };
    for skip in 0..4 {
        let real_time = emission_slope(&bursty(1.0, skip)).unwrap();
        assert!(
            (0.99..=1.01).contains(&real_time),
            "phase {skip}: a device at real time read {real_time}"
        );
        let slow = emission_slope(&bursty(2.0 / 3.0, skip)).unwrap();
        assert!(
            (0.65..=0.68).contains(&slow),
            "phase {skip}: a device at two thirds read {slow}"
        );
    }
    assert_eq!(emission_slope(&[]), None);
}

/// Did the mixer emit at real time *against the device's own counter*?
///
/// This is the term every in-crate pacing test holds correct by construction, and the
/// whole reason this file exists: `mixer::tests`' `Recorder` derives `frames_played` from
/// the wall clock, so a device whose clock ran fast or slow could not fail one of them.
///
/// The band stays ±5% rather than #204's proposed 1%: this runs in a VM on a shared CI
/// box, and a band that goes red under load is a band that stops being believed (#156).
/// With [`emission_slope`] it is now centred: readings sit within 0.2% of real time, so
/// it is sharp in both directions rather than the −7%/+2.6% the window count left.
fn emission_is_real_time(passes: &[(Instant, usize)]) {
    let emission = emission_slope(passes).expect("the mixer ran no passes over the window");
    assert!(
        (0.95..=1.05).contains(&emission),
        "the mixer emitted at {:.1}% of real time against the device's own counter over {} \
         passes; that counter and the wall disagree, which every input-side figure would \
         miss",
        emission * 100.0,
        passes.len()
    );
}

/// Why one attempt at a measurement could not be taken *on this box*, with the premise's
/// own report. A value, not a panic: one sample of a box is not evidence about it (#378,
/// whose `output_stream.rs` this mirrors).
struct Unmeasurable(String);

/// How many independent attempts the packet measurement gets before its premise becomes
/// the report. Three, as in `output_stream.rs`.
const MEASUREMENT_ATTEMPTS: usize = 3;

/// Attempt a measurement until it is taken. Reds the run, with every refusal's reason,
/// only when all of them were refused, so a box that can never measure still says so
/// rather than passing having measured nothing.
fn measured(what: &str, mut attempt: impl FnMut() -> Result<(), Unmeasurable>) {
    let mut refused = Vec::new();
    for n in 1..=MEASUREMENT_ATTEMPTS {
        match attempt() {
            Ok(()) => {
                if !refused.is_empty() {
                    println!(
                        "{what}: measured on attempt {n} of {MEASUREMENT_ATTEMPTS}; {} earlier \
                         attempt(s) could not",
                        refused.len()
                    );
                }
                return;
            }
            Err(Unmeasurable(why)) => {
                println!("{what}: attempt {n} of {MEASUREMENT_ATTEMPTS} could not measure: {why}");
                refused.push(format!("attempt {n}: {why}"));
            }
        }
    }
    panic!(
        "{what}: all {MEASUREMENT_ATTEMPTS} attempts landed inside the premise, so this box \
         cannot measure it; not a defect in the mixer, but nothing here was checked either. {}",
        refused.join(" || ")
    );
}

/// The saturating test above is flow-controlled by the thing it measures, so it can only
/// see the average rate. This is the honest producer #175 demanded — one on its own
/// deadline clock, delivering in packets at AirPlay's ALAC cadence — against the *real*
/// device counter, which is the one term the in-crate tests hold correct by construction.
///
/// A tap records exactly what the device was given, which catches both ways the device's
/// clock can lie: a counter running fast drains the ring ahead of arrival and the output
/// grows holes (audible share falls); a counter running slow throttles emission below
/// real time (the slope of the tap's frames falls, and a live ring sheds against it).
#[test]
#[ignore = "needs a real PipeWire sink"]
fn a_packet_source_on_its_own_clock_survives_a_real_device() {
    measured("a packet source against a real device", packet_source_once);
}

/// One attempt at [`a_packet_source_on_its_own_clock_survives_a_real_device`]: a fresh
/// mixer, device and producer, measured through.
fn packet_source_once() -> Result<(), Unmeasurable> {
    /// One ALAC packet, as AirPlay sends it.
    const PACKET: usize = 352;

    #[derive(Default)]
    struct Collect(Mutex<Vec<f32>>);
    impl MixTap for Collect {
        fn mixed(&self, _at: Instant, stereo: &[f32]) {
            self.0.lock().unwrap().extend_from_slice(stereo);
        }
    }

    let selector = OutputSelector::new(OutputSelection::SystemDefault);
    let mixer = AudioMixer::new(output_factory(selector));
    let tap = Arc::new(Collect::default());
    mixer.add_tap(Arc::clone(&tap) as Arc<dyn MixTap>);
    let passes = Arc::new(Passes::default());
    mixer.add_tap(Arc::clone(&passes) as Arc<dyn MixTap>);
    let mut input = mixer.input(pipeline::mixer::Backpressure::Live);
    input.format(SOURCE_RATE, CHANNELS).unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let producer = {
        let stop = Arc::clone(&stop);
        std::thread::spawn(move || {
            let block = PcmBlock {
                sample_rate: SOURCE_RATE,
                channels: CHANNELS,
                samples: vec![AMPLITUDE; PACKET * usize::from(CHANNELS)],
                pts: Duration::ZERO,
            };
            let period =
                Duration::from_nanos(1_000_000_000u64 * PACKET as u64 / u64::from(SOURCE_RATE));
            let started = Instant::now();
            let mut next = started;
            let mut sent = 0u64;
            while !stop.load(Ordering::Relaxed) {
                input.write(&block).unwrap();
                sent += 1;
                next += period;
                if let Some(wait) = next.checked_duration_since(Instant::now()) {
                    std::thread::sleep(wait);
                }
            }
            (sent, started.elapsed())
        })
    };

    std::thread::sleep(WARMUP);
    let from = tap.0.lock().unwrap().len();
    let passes_from = passes.len();
    let before = mixer.counters();
    std::thread::sleep(WINDOW);
    let heard = tap.0.lock().unwrap()[from..].to_vec();
    let window_passes = passes.since(passes_from);
    let window = mixer.counters().since(&before);
    stop.store(true, Ordering::Relaxed);
    let (sent, producing) = producer.join().unwrap();

    // The harness's own honesty first, as in `mixer::tests`' sibling of this test: a
    // producer that was parked could not keep its schedule, and the mixer then padded
    // real gaps — which every assertion below would misattribute to the device's clock,
    // to the drain, or to #177 (#237). `nix/mixer-vm-test.nix` runs this on four
    // dedicated cores precisely because of this hazard; the check is what says so when
    // that stops being enough. A refusal rather than a panic, so a parked producer costs
    // an attempt rather than the run.
    #[allow(clippy::cast_precision_loss)]
    let offered = sent as f64 * PACKET as f64 / producing.as_secs_f64();
    if offered <= f64::from(SOURCE_RATE) * 0.97 {
        return Err(Unmeasurable(format!(
            "the producer only kept {offered:.0} frames/s of its {SOURCE_RATE} Hz schedule; \
             it was made to wait, so the measurements below mean nothing"
        )));
    }

    let frames = heard.chunks_exact(usize::from(CHANNELS));
    let total = frames.len();
    let audible = frames.filter(|f| f.iter().any(|s| *s != 0.0)).count();
    let carried = audible as f64 / total as f64;
    println!(
        "{audible}/{total} device frames carried audio ({:.1}%); emission at {:.2}% of real \
         time over {} passes; {window:?}",
        carried * 100.0,
        emission_slope(&window_passes).unwrap_or(0.0) * 100.0,
        window_passes.len(),
    );
    assert!(
        carried > 0.97,
        "only {:.1}% of what the device was given carried audio against a real-time \
         packet source; the device's clock is running ahead of the room, or the drain is \
         inventing silence it does not need",
        carried * 100.0
    );
    emission_is_real_time(&window_passes);

    // The mixer's own books rather than the tap's. Worth having because they fail
    // differently: the tap can only see zeros, and zeros the *source* sent look identical
    // to zeros the mixer made up. These name which it was.
    invented_is_negligible(&window);
    assert_eq!(
        window.shed, 0,
        "the mixer shed {} frames from a source delivering at exactly real time; \
         `Backpressure::Live` sheds when a sender runs past its budget, so a sender that \
         is not running ahead being shed means the drain is below real time — which is \
         #177's signature, from the other side",
        window.shed
    );
    Ok(())
}
