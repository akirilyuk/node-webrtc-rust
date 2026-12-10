//! Debug only (draft PR, never merged): score CI tap audio against the enrollment, gate window grid.
//! args: <model> <enroll.wav> <u2.wav>...
#[path = "support/mod.rs"]
#[allow(dead_code)]
mod support;
use sherpa_onnx::{SpeakerEmbeddingExtractor, SpeakerEmbeddingExtractorConfig};
use std::path::Path;
const SR: i32 = 16000;
const SPM: usize = 16;
fn cos(a: &[f32], b: &[f32]) -> f32 {
    let d: f32 = a.iter().zip(b).map(|(x, y)| x * y).sum();
    let na: f32 = a.iter().map(|x| x * x).sum::<f32>().sqrt();
    let nb: f32 = b.iter().map(|x| x * x).sum::<f32>().sqrt();
    if na == 0.0 || nb == 0.0 { 0.0 } else { d / (na * nb) }
}
fn main() {
    let a: Vec<String> = std::env::args().collect();
    let cfg = SpeakerEmbeddingExtractorConfig { model: Some(a[1].clone()), num_threads: 1, ..Default::default() };
    let ex = SpeakerEmbeddingExtractor::create(&cfg).expect("model");
    let embed = |s: &[f32]| -> Option<Vec<f32>> {
        let st = ex.create_stream()?;
        st.accept_waveform(SR, s);
        st.input_finished();
        if !ex.is_ready(&st) { return None; }
        ex.compute(&st)
    };
    let enroll = support::read_wav(Path::new(&a[2])).unwrap();
    let r = embed(&enroll).unwrap();
    if std::env::var("SWEEP").is_ok() {
        // Emulate the gate rule over grid offsets U (no pre-roll): confirm = window k>=2 >= 0.459
        // after an other window; near-miss = window in [0.30, 0.459) whose stretch
        // [U+(k-2)*1500, U+k*1500) has a 750/125 sub-window >= 0.459.
        let s = support::read_wav(Path::new(&a[3])).unwrap();
        let ms = s.len() / SPM;
        let sc = |x: usize, y: usize| embed(&s[x * SPM..y.min(ms) * SPM]).map(|e| cos(&r, &e)).unwrap_or(-1.0);
        let (mut miss, mut total) = (0, 0);
        let mut u = 0;
        while u < 1500 {
            let mut how = String::from("MISS");
            let mut ws = Vec::new();
            let mut k = 1;
            while u + k * 1500 <= ms {
                let w = sc(u + (k - 1) * 1500, u + k * 1500);
                ws.push(format!("{w:.2}"));
                if k >= 2 && w >= 0.459 { how = format!("confirm w{k}"); break; }
                if k >= 2 && w >= 0.30 {
                    let lo = u + (k - 2) * 1500; let hi = u + k * 1500;
                    let mut t0 = lo; let mut best = -1.0f32;
                    while t0 + 750 <= hi { best = best.max(sc(t0, t0 + 750)); t0 += 125; }
                    if best >= 0.459 { how = format!("near-miss w{k} sub={best:.3}"); break; }
                }
                k += 1;
            }
            total += 1; if how == "MISS" { miss += 1; }
            println!("U={u} {how} windows {}", ws.join(" "));
            u += 50;
        }
        println!("misses {miss}/{total}");
        return;
    }
    if let Ok(t) = std::env::var("FIT") {
        // FIT="0.242,0.285,..." = CI scores of windows 2.. ; clip k = [U+(k-1)*1500-300, U+k*1500)
        let tgt: Vec<f32> = t.split(',').map(|x| x.parse().unwrap()).collect();
        let s = support::read_wav(Path::new(&a[3])).unwrap();
        let ms = s.len() / SPM;
        let win = |u: usize, k: usize| -> f32 {
            let pre: usize = std::env::var("PRE").ok().and_then(|v| v.parse().ok()).unwrap_or(300); let a0 = (u + (k - 1) * 1500).saturating_sub(pre);
            let b0 = (u + k * 1500).min(ms);
            if b0 <= a0 + 100 { return f32::NAN; }
            embed(&s[a0 * SPM..b0 * SPM]).map(|e| cos(&r, &e)).unwrap_or(f32::NAN)
        };
        let mut fits: Vec<(f32, usize)> = Vec::new();
        let mut u = 0;
        while u + 1500 * (tgt.len() ) <= ms + 1500 {
            let err: f32 = tgt.iter().enumerate().map(|(i, t)| { let w = win(u, i + 2); if w.is_nan() { 1.0 } else { (w - t).abs() } }).sum::<f32>() / tgt.len() as f32;
            fits.push((err, u));
            u += 5;
        }
        fits.sort_by(|x, y| x.0.partial_cmp(&y.0).unwrap());
        for (err, u) in fits.iter().take(3) {
            let ws: Vec<String> = (1..=tgt.len() + 1).map(|k| format!("{:.3}", win(*u, k))).collect();
            println!("U={u} ms mean|err|={err:.4} windows {}", ws.join(" "));
        }
        let u = fits[0].1;
        // stage-2 sub-windows 750/125 over each window pair stretch (prev window start .. this window end)
        for k in 2..=tgt.len() + 1 {
            let lo = u + (k - 2) * 1500;
            let hi = (u + k * 1500).min(ms);
            let mut best = (-1.0f32, 0);
            let mut n = 0;
            let mut t0 = lo;
            while t0 + 750 <= hi { if let Some(e) = embed(&s[t0 * SPM..(t0 + 750) * SPM]) { let c = cos(&r, &e); n += 1; if c > best.0 { best = (c, t0); } } t0 += 125; }
            println!("stretch w{}..w{} [{lo},{hi}) ms: sub-windows={n} best={:.3} at {} ms", k - 1, k, best.0, best.1);
        }
        return;
    }
    for f in &a[3..] {
        let s = support::read_wav(Path::new(f)).unwrap();
        let ms = s.len() / SPM;
        println!("== {f} ({ms} ms)");
        let mut line = String::new();
        let mut k = 0;
        while k * 1500 < ms {
            let (x, y) = (k * 1500 * SPM, ((k + 1) * 1500 * SPM).min(s.len()));
            if let Some(e) = embed(&s[x..y]) { line += &format!(" w{}[{}..]={:.3}", k + 1, k * 1500, cos(&r, &e)); }
            k += 1;
        }
        println!("grid1500:{line}");
        let mut t = 0;
        let mut best = (-1.0f32, 0usize);
        let mut sub = String::new();
        while t + 750 <= ms {
            if let Some(e) = embed(&s[t * SPM..(t + 750) * SPM]) {
                let c = cos(&r, &e);
                if c > best.0 { best = (c, t); }
                if t + 4000 >= ms { sub += &format!(" {t}:{c:.3}"); }
            }
            t += 125;
        }
        println!("sub750/125 last 4 s:{sub}");
        println!("best sub-window {:.3} at {} ms", best.0, best.1);
        for tail in [1500usize, 2000, 2500] {
            if ms > tail { if let Some(e) = embed(&s[(ms - tail) * SPM..]) { println!("last {tail} ms = {:.3}", cos(&r, &e)); } }
        }
    }
}
