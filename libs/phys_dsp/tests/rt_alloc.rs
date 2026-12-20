use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use makepad_phys_dsp::*;

static TRACKING: AtomicBool = AtomicBool::new(false);
static ALLOCS: AtomicUsize = AtomicUsize::new(0);
static DEALLOCS: AtomicUsize = AtomicUsize::new(0);

struct CountingAlloc;

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if TRACKING.load(Ordering::Relaxed) {
            ALLOCS.fetch_add(1, Ordering::Relaxed);
        }
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if TRACKING.load(Ordering::Relaxed) {
            DEALLOCS.fetch_add(1, Ordering::Relaxed);
        }
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if TRACKING.load(Ordering::Relaxed) {
            ALLOCS.fetch_add(1, Ordering::Relaxed);
        }
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAlloc = CountingAlloc;

#[test]
fn zero_alloc_on_all_hot_dsp_paths() {
    let fs = 48_000.0;

    // Pre-allocate all primitives outside the RT region.
    let mut rng = NoiseGen::new(777);
    let mut dl1 = FracDelay::new(256, ThiranOrder::Order1);
    dl1.set_delay_exact(123.45, std::f64::consts::TAU * 390.0 / fs);
    let mut dl3 = FracDelay::new(256, ThiranOrder::Order3);
    dl3.set_delay_exact(123.45, std::f64::consts::TAU * 390.0 / fs);

    let mut loss = PassiveLoss::fit(fs, 261.63, 0.25, 3.0e-4, 1.8e-7);
    let mut shelf = PassiveShelf1::from_t60(fs, 0.005, 0.12, 0.03, 3000.0);
    let mut bp = RbjBandpass::new(fs, 440.0, 20.0);
    let mut bq = Biquad::peaking(fs, 2500.0, 2.2, 6.0);
    let mut bw2 = Butterworth2::new(fs, 1000.0);
    let mut bw4 = Butterworth4::lowpass(fs, 0.22 * fs);
    let mut lr2 = LinkwitzRiley2::new(fs, 1000.0);
    let mut lr4 = LinkwitzRiley4::new(fs, 1000.0);
    let mut dc = DcBlocker::new(fs, 15.0);
    let mut lp1 = OnePoleLp::new(fs, 2500.0);
    let mut hp1 = OnePoleHp::new(fs, 85.0);

    let mut disp = DispersionCascade::design(fs, 261.63, 3.3e-4, 8);
    let star = ResistiveStar::new([1.2, 1.2, 1.2], 40.0);
    let mut rlc = WdfSeriesRlc::from_rmk(fs, 2.0, 0.003, 4000.0);
    let mut gcl = WdfParallelGcl::new(fs, 0.5, 1e-4, 5e-4);
    let mut bridge = CoupledBridge2x2::new(fs, 80.0, 1440.0, 50.0, 0.006, 3.6, 3.6);

    let hparams = StulovHammerParams::from_contact_time(0.0034, 2.65, 0.36, 0.25e-3, 2.2, 1.6e-3);
    let mut hammer = StulovHammer::new(hparams);
    hammer.strike(2.5);
    let crown = CrownKernel::new(7.0);
    let mut bow = MswBowSolver::new(MswParams::default());
    let mut adaa = Adaa1Tanh::new();
    let mut squarer = BandlimitedSquarer::new(fs);
    let mut dec2 = HalfBandDecimator2x::new();
    let mut dec4 = HalfBandDecimator4x::new();

    let modes = [
        ModalSpec::from_q(98.0, 12.0, 0.9, 0.8),
        ModalSpec::from_q(195.0, 18.0, -0.8, -0.9),
        ModalSpec::from_q(440.0, 22.0, 0.5, -0.5),
    ];
    let mut body8 = BodyResonator::new_8line(fs, 1000.0, &modes, 0.12, 0.03, 3500.0, Some(82.0));
    let tap_weights = [0.5_f64; 8 * 3];
    let mut body16 = BodyResonator::new_16line_multitap(
        fs,
        1000.0,
        &modes,
        8,
        &tap_weights,
        0.09,
        0.025,
        3000.0,
        Some(82.0),
    );
    let mut mic_src = StereoMicSource::new(fs, MicArrayPreset::Ortf, false, [-0.5, 1.2, 0.0], 2.0);
    let mut mic_arr = StereoMicArray::new(
        fs,
        MicArrayPreset::SpacedAb {
            spacing_m: 0.45,
            cardioid: 0.5,
        },
        false,
        &[[-0.6, 0.8, 0.0], [0.0, 0.8, 0.0], [0.6, 0.8, 0.0]],
    );
    let mut room = RoomFdn::new(fs, RoomFdnConfig::default());
    let mut drift = SlowDrift::new(5, fs, 0.2, 6.0);

    ALLOCS.store(0, Ordering::SeqCst);
    DEALLOCS.store(0, Ordering::SeqCst);
    TRACKING.store(true, Ordering::SeqCst);

    let mut sink = 0.0_f64;
    let mut vv_out = [0.0; 3];
    let mut vh_out = [0.0; 3];

    for n in 0..512 {
        let x = rng.next_f64() * 0.25;
        let y1 = dl1.process_thiran(x);
        let y2 = dl3.process_lagrange(y1, 80.5 + 0.25 * ((n as f64) * 0.02).sin());
        let g = crown.gather_delay(&dl1, 32);
        crown.inject_delay(&mut dl1, 32, 1e-4 * x);

        let f = loss.process(y2 + g);
        let f = shelf.process(f);
        let f = bp.process(f) + bq.process(f);
        let (bl, bh) = bw2.split(f);
        let f = bw4.process(bl + bh);
        let (ll, lh) = lr2.split(f);
        let (l4, h4) = lr4.split(ll + lh);
        let f = hp1.process(lp1.process(dc.process(l4 + h4)));
        let d = disp.process(f);

        let (vj, fl, _so) = star.scatter([d, x, -x], 0.0);
        let (_vp, rlc_out, _rf) = rlc.scatter_1port(1.5, vj);
        let (_pp, gcl_out, _gu) = gcl.scatter_1port(1.5, fl);
        let bo = bridge.scatter(
            1.2,
            &[d, x, rlc_out],
            &[gcl_out, -x, d],
            0.0,
            0.0,
            &mut vv_out,
            &mut vh_out,
        );

        let hf = hammer.step(1.0 / 192_000.0, bo.v_v, 1.1);
        let bs = solve_bernoulli_flow(x, 0.7, 0.45);
        let (bbo, bno, _msw) = bow.scatter(x, -x, 0.45, 0.25, 0.8);
        let sat = adaa.process(bs.flow + bbo + bno + hf * 1e-3);
        let sq = squarer.process(sat);
        let d2 = dec2.decimate(sat, sq);
        let d4 = dec4.decimate([sat, sq, d2, x]);

        let (b8l, b8r) = body8.process_mono(d4);
        let (b16l, b16r) = body16.process_taps(&[d4, b8l, b8r, 0.0, 0.0, 0.0, 0.0, x]);
        let (ml, mr) = mic_src.process(b16l);
        let (al, ar) = mic_arr.process_sources(&[b16l, b16r, ml]);
        let (rl, rr) = room.process(soft_clip_c1(al + ml, 0.891), soft_clip_c1(ar + mr, 0.891));

        if n == 256 {
            drift.set_band(fs, 0.1, 4.0);
            drift.reseed(9);
        }
        sink += rl + rr + vv_out[0] + vh_out[0] + 1e-3 * drift.tick();
    }

    TRACKING.store(false, Ordering::SeqCst);
    let allocs = ALLOCS.load(Ordering::SeqCst);
    let deallocs = DEALLOCS.load(Ordering::SeqCst);

    assert!(sink.is_finite(), "non-finite output in RT loop");
    assert_eq!(
        allocs, 0,
        "detected {} heap allocations on RT audio hot path",
        allocs
    );
    assert_eq!(
        deallocs, 0,
        "detected {} heap deallocations on RT audio hot path",
        deallocs
    );
}
