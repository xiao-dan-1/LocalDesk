//! Deterministic test-only generator. Cases are lists of integer choices.
//! Fixed fields default to zero after deletion, operations disappear entirely.
use std::panic::{catch_unwind, AssertUnwindSafe};

pub struct SplitMix64(u64);

impl SplitMix64 {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        z ^ (z >> 31)
    }

    fn integer(&mut self) -> u64 {
        const EDGES: &[u64] = &[
            0,
            1,
            2,
            7,
            8,
            31,
            32,
            63,
            127,
            255,
            256,
            65535,
            1 << 31,
            (1 << 31) - 1,
            u32::MAX as u64,
            1 << 63,
            u64::MAX - 1,
            u64::MAX,
        ];
        let n = self.next();
        if n & 3 == 0 {
            EDGES[(n >> 2) as usize % EDGES.len()]
        } else {
            self.next()
        }
    }
}

#[derive(Debug)]
pub struct Case(pub Vec<u64>);
impl Case {
    pub fn at(&self, i: usize) -> u64 {
        self.0.get(i).copied().unwrap_or(0)
    }
    pub fn float(&self, i: usize) -> f32 {
        let n = self.at(i) as u32;
        match n % 16 {
            0 => f32::NAN,
            1 => f32::INFINITY,
            2 => f32::NEG_INFINITY,
            3 => -0.,
            4 => 1e30,
            5 => -1e30,
            6..=9 => n as f32 / u32::MAX as f32,
            _ => f32::from_bits(n),
        }
    }
    pub fn bytes(&self) -> Vec<u8> {
        self.0.iter().flat_map(|v| v.to_le_bytes()).collect()
    }
    pub fn text(&self) -> String {
        self.0
            .iter()
            .map(|&v| char::from_u32((v % 0x110000) as u32).unwrap_or('\u{fffd}'))
            .collect()
    }
}

fn minimize(mut c: Case, fails: impl Fn(&Case) -> bool) -> Case {
    loop {
        let mut changed = false;
        let mut chunk = c.0.len();
        while chunk > 0 {
            let mut start = 0;
            while start + chunk <= c.0.len() {
                let mut trial = Case(c.0.clone());
                trial.0.drain(start..start + chunk);
                if fails(&trial) {
                    c = trial;
                    changed = true;
                } else {
                    start += 1;
                }
            }
            chunk /= 2;
        }
        for i in 0..c.0.len() {
            let mut step = c.0[i];
            while step > 0 {
                if let Some(v) = c.0[i].checked_sub(step) {
                    let mut trial = Case(c.0.clone());
                    trial.0[i] = v;
                    if fails(&trial) {
                        c = trial;
                        changed = true;
                    }
                }
                step /= 2;
            }
        }
        if !changed {
            return c;
        }
    }
}

pub fn check(property: impl Fn(&Case)) {
    let seed = std::env::var("LOCALDESK_PBT_SEED")
        .map(|s| {
            u64::from_str_radix(
                s.trim_start_matches("0x"),
                if s.starts_with("0x") { 16 } else { 10 },
            )
            .unwrap_or_else(|_| panic!("invalid LOCALDESK_PBT_SEED"))
        })
        .unwrap_or(0x1ce5_ba5e_51ab_2026);
    let cases = std::env::var("LOCALDESK_PBT_CASES")
        .map(|s| {
            s.parse::<usize>()
                .unwrap_or_else(|_| panic!("invalid LOCALDESK_PBT_CASES"))
        })
        .unwrap_or(256);
    assert!(cases > 0);
    let mut rng = SplitMix64(seed);
    for index in 0..cases {
        let len = match index {
            0 => 32,
            1 => 0,
            2 => 1,
            _ => (rng.next() % 65) as usize,
        };
        let case = Case((0..len).map(|_| rng.integer()).collect());
        let run = |c: &Case| catch_unwind(AssertUnwindSafe(|| property(c)));
        if let Err(err) = run(&case) {
            let original = case.0.len();
            let smallest = minimize(case, |c| run(c).is_err());
            let reason = err
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| err.downcast_ref::<&str>().copied())
                .unwrap_or("property panicked");
            panic!("seed={seed} case={index} original_len={original} minimal={:?} original_error={reason}",smallest.0);
        }
    }
}

#[test]
fn shrinks_sequence_and_integer() {
    let mut input = vec![1; 32];
    input[20] = 243;
    let reduced = minimize(Case(input), |x| x.0.iter().any(|&v| v >= 7));
    assert_eq!(reduced.0, [7]);
    let edges = Case(vec![0, 1, 2, 3, 4, 5]);
    assert!(edges.float(0).is_nan() && edges.float(1).is_infinite());
    assert_eq!(edges.float(3).to_bits(), (-0.0f32).to_bits());
    assert_eq!(edges.bytes().len(), 48);
    assert_eq!(edges.text().chars().count(), 6);
}
