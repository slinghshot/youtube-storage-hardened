//! Reed–Solomon codes over GF(2^8): systematic encoding, and decoding of errors at unknown
//! positions together with erasures at known positions.
//!
//! The conventions match QR codes and most byte-oriented RS libraries: field polynomial
//! x^8 + x^4 + x^3 + x^2 + 1 (0x11D), generator α = 2, first consecutive root α^0. Byte i of
//! an n-byte codeword is the coefficient of x^(n-1-i), data first, parity last. A codeword
//! shorter than 255 bytes is a shortened code: its missing leading bytes are zero.
//!
//! A codeword with `parity` check bytes can be repaired when 2·errors + erasures ≤ parity.
//! Beyond that, decoding usually reports the damage, but can occasionally produce a different
//! valid codeword; callers rely on authentication (AES-GCM, CRC) to catch that.
#![cfg_attr(not(test), allow(dead_code))] // Used by the v3 layout, added in a later commit.

const fn tables() -> ([u8; 512], [u8; 256]) {
    let mut exp = [0u8; 512];
    let mut log = [0u8; 256];
    let mut x: u16 = 1;
    let mut i = 0;
    while i < 255 {
        exp[i] = x as u8;
        log[x as usize] = i as u8;
        x <<= 1;
        if x & 0x100 != 0 {
            x ^= 0x11D;
        }
        i += 1;
    }
    // A doubled table lets products index exp[log a + log b] without a modulo.
    while i < 512 {
        exp[i] = exp[i - 255];
        i += 1;
    }
    (exp, log)
}

const TABLES: ([u8; 512], [u8; 256]) = tables();
const EXP: [u8; 512] = TABLES.0;
const LOG: [u8; 256] = TABLES.1;

fn mul(a: u8, b: u8) -> u8 {
    if a == 0 || b == 0 {
        0
    } else {
        EXP[usize::from(LOG[usize::from(a)]) + usize::from(LOG[usize::from(b)])]
    }
}

/// a / b for b ≠ 0.
fn div(a: u8, b: u8) -> u8 {
    if a == 0 {
        0
    } else {
        EXP[usize::from(LOG[usize::from(a)]) + 255 - usize::from(LOG[usize::from(b)])]
    }
}

/// 1 / a for a ≠ 0.
fn inverse(a: u8) -> u8 {
    EXP[255 - usize::from(LOG[usize::from(a)])]
}

/// α^power.
fn alpha(power: usize) -> u8 {
    EXP[power % 255]
}

// Polynomials below are little-endian: element i is the coefficient of x^i.

fn poly_mul(a: &[u8], b: &[u8]) -> Vec<u8> {
    let mut product = vec![0; a.len() + b.len() - 1];
    for (i, &x) in a.iter().enumerate() {
        if x != 0 {
            for (j, &y) in b.iter().enumerate() {
                product[i + j] ^= mul(x, y);
            }
        }
    }
    product
}

fn poly_eval(poly: &[u8], x: u8) -> u8 {
    poly.iter().rev().fold(0, |acc, &c| mul(acc, x) ^ c)
}

/// The shortest LFSR (connection polynomial, λ0 = 1) that generates `syndromes`, and its
/// length L.
fn berlekamp_massey(syndromes: &[u8]) -> (Vec<u8>, usize) {
    let mut current = vec![1u8];
    let mut previous = vec![1u8];
    let mut length = 0;
    let mut shift = 1;
    let mut last_discrepancy = 1u8;
    for n in 0..syndromes.len() {
        let mut discrepancy = syndromes[n];
        for i in 1..=length.min(current.len() - 1) {
            discrepancy ^= mul(current[i], syndromes[n - i]);
        }
        if discrepancy == 0 {
            shift += 1;
            continue;
        }
        let saved = current.clone();
        let scale = div(discrepancy, last_discrepancy);
        if current.len() < previous.len() + shift {
            current.resize(previous.len() + shift, 0);
        }
        for (i, &coefficient) in previous.iter().enumerate() {
            current[i + shift] ^= mul(scale, coefficient);
        }
        if 2 * length <= n {
            length = n + 1 - length;
            previous = saved;
            last_discrepancy = discrepancy;
            shift = 1;
        } else {
            shift += 1;
        }
    }
    while current.len() > 1 && current[current.len() - 1] == 0 {
        current.pop();
    }
    (current, length)
}

/// The codeword could not be repaired: there was more damage than the parity can fix.
#[derive(Debug, PartialEq)]
pub struct Uncorrectable;

/// A Reed–Solomon code with a fixed number of parity bytes per codeword.
pub struct Code {
    parity: usize,
    /// Generator polynomial, big-endian and monic: generator[0] = 1.
    generator: Vec<u8>,
}

impl Code {
    /// A code with `parity` check bytes (1..=254).
    pub fn new(parity: usize) -> Self {
        assert!((1..255).contains(&parity), "parity must be 1..=254");
        // g(x) = (x - α^0)(x - α^1)…(x - α^(parity-1))
        let mut generator = vec![1u8];
        for j in 0..parity {
            generator = poly_mul(&generator, &[alpha(j), 1]);
        }
        generator.reverse();
        Self { parity, generator }
    }

    pub fn parity(&self) -> usize {
        self.parity
    }

    /// Compute the parity bytes for `data`. data.len() + parity must be at most 255.
    pub fn encode(&self, data: &[u8], parity: &mut [u8]) {
        assert!(parity.len() == self.parity && data.len() + self.parity <= 255);
        parity.fill(0);
        for &byte in data {
            let feedback = byte ^ parity[0];
            parity.copy_within(1.., 0);
            parity[self.parity - 1] = 0;
            if feedback != 0 {
                for (slot, &g) in parity.iter_mut().zip(&self.generator[1..]) {
                    *slot ^= mul(g, feedback);
                }
            }
        }
    }

    fn syndromes(&self, codeword: &[u8]) -> Vec<u8> {
        (0..self.parity)
            .map(|j| {
                let x = alpha(j);
                codeword.iter().fold(0, |acc, &byte| mul(acc, x) ^ byte)
            })
            .collect()
    }

    /// Repair `codeword` (data followed by parity) in place. `erasures` lists positions known
    /// to be unreliable. Returns how many bytes were changed.
    pub fn decode(&self, codeword: &mut [u8], erasures: &[usize]) -> Result<usize, Uncorrectable> {
        let (n, parity) = (codeword.len(), self.parity);
        if n > 255 || n <= parity {
            return Err(Uncorrectable);
        }
        let syndromes = self.syndromes(codeword);
        if syndromes.iter().all(|&s| s == 0) {
            return Ok(0);
        }
        let mut erased = erasures.to_vec();
        erased.sort_unstable();
        erased.dedup();
        if erased.len() > parity || erased.iter().any(|&i| i >= n) {
            return Err(Uncorrectable);
        }
        // Position i has locator X = α^(n-1-i).
        let locator = |i: usize| alpha(n - 1 - i);
        // Erasure locator Γ(x) = Π (1 + X x).
        let mut gamma = vec![1u8];
        for &i in &erased {
            gamma = poly_mul(&gamma, &[1, locator(i)]);
        }
        // Forney syndromes: coefficients s..parity of Γ(x)·S(x) depend only on the errors.
        let forney = poly_mul(&gamma, &syndromes);
        let (error_locator, errors) = berlekamp_massey(&forney[erased.len()..parity]);
        if 2 * errors + erased.len() > parity {
            return Err(Uncorrectable);
        }
        let lambda = poly_mul(&error_locator, &gamma);
        let degree = lambda.iter().rposition(|&c| c != 0).unwrap_or(0);
        // Chien search over real positions only, so a root in the shortened (virtual) part of
        // the code is never accepted: it makes the root count fall short of the degree.
        let positions: Vec<usize> = (0..n)
            .filter(|&i| poly_eval(&lambda, inverse(locator(i))) == 0)
            .collect();
        if positions.len() != degree {
            return Err(Uncorrectable);
        }
        // Forney's algorithm with first root α^0: Y = X·Ω(X⁻¹) / Λ'(X⁻¹).
        let mut omega = poly_mul(&syndromes, &lambda);
        omega.truncate(parity);
        let derivative: Vec<u8> = lambda
            .iter()
            .enumerate()
            .skip(1)
            .map(|(i, &c)| if i % 2 == 1 { c } else { 0 })
            .collect();
        let mut changed = 0;
        for &i in &positions {
            let x = locator(i);
            let denominator = poly_eval(&derivative, inverse(x));
            if denominator == 0 {
                return Err(Uncorrectable);
            }
            let magnitude = mul(x, div(poly_eval(&omega, inverse(x)), denominator));
            if magnitude != 0 {
                codeword[i] ^= magnitude;
                changed += 1;
            }
        }
        if self.syndromes(codeword).iter().any(|&s| s != 0) {
            return Err(Uncorrectable);
        }
        Ok(changed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::{rngs::StdRng, seq::SliceRandom, Rng, SeedableRng};

    fn codeword(code: &Code, data: &[u8]) -> Vec<u8> {
        let mut parity = vec![0; code.parity()];
        code.encode(data, &mut parity);
        [data, &parity].concat()
    }

    #[test]
    fn field_tables_are_consistent() {
        for a in 1..=255u8 {
            assert_eq!(mul(a, inverse(a)), 1);
            for b in [1u8, 2, 3, 0x53, 0xca, 0xff] {
                assert_eq!(div(mul(a, b), b), a);
            }
        }
        // 0x53 · 0xca = 0x01 in the AES field, but this field uses 0x11D, not 0x11B.
        assert_eq!(mul(2, 0x80), 0x1d);
    }

    #[test]
    fn matches_the_qr_code_known_answer() {
        // QR code version 1-M, "HELLO WORLD" example: 16 data codewords, 10 EC codewords.
        let data = [
            0x40, 0xd2, 0x75, 0x47, 0x76, 0x17, 0x32, 0x06, 0x27, 0x26, 0x96, 0xc6, 0xc6, 0x96,
            0x70, 0xec,
        ];
        let expected = [0xbc, 0x2a, 0x90, 0x13, 0x6b, 0xaf, 0xef, 0xfd, 0x4b, 0xe0];
        let mut parity = [0; 10];
        Code::new(10).encode(&data, &mut parity);
        assert_eq!(parity, expected);
    }

    #[test]
    fn corrects_errors_and_erasures_within_capacity() {
        let mut rng = StdRng::seed_from_u64(1);
        for parity in [1, 2, 7, 16, 32, 64] {
            let code = Code::new(parity);
            for length in [parity + 1, parity + 20, 255] {
                for _ in 0..40 {
                    let data: Vec<u8> = (0..length - parity).map(|_| rng.gen()).collect();
                    let clean = codeword(&code, &data);
                    let erasures = rng.gen_range(0..=parity);
                    let errors = rng.gen_range(0..=(parity - erasures) / 2);
                    let mut positions: Vec<usize> = (0..length).collect();
                    positions.shuffle(&mut rng);
                    let mut damaged = clean.clone();
                    for &i in &positions[..errors + erasures] {
                        damaged[i] ^= rng.gen_range(1..=255u8);
                    }
                    // Erasures may also cover bytes that happen to be intact.
                    let erased = &positions[errors..errors + erasures];
                    let changed = code.decode(&mut damaged, erased);
                    assert_eq!(changed, Ok(errors + erasures), "parity {parity} n {length}");
                    assert_eq!(damaged, clean);
                }
            }
        }
    }

    #[test]
    fn erased_bytes_that_were_correct_cost_nothing() {
        let code = Code::new(8);
        let clean = codeword(&code, b"intact data");
        let mut copy = clean.clone();
        assert_eq!(code.decode(&mut copy, &[0, 1, 2, 3, 4, 5, 6, 7]), Ok(0));
        assert_eq!(copy, clean);
    }

    #[test]
    fn reports_damage_beyond_capacity_without_panicking() {
        // With 2 parity bytes a damaged 255-byte word lies next to another codeword about
        // 99% of the time (41% averaged over these lengths), so miscorrection is expected;
        // with 32 parity bytes it is astronomically rare.
        let mut rng = StdRng::seed_from_u64(2);
        for (parity, allowed) in [(2, 300), (8, 20), (32, 0)] {
            let code = Code::new(parity);
            let mut miscorrected = 0;
            for length in [parity + 1, 60, 255] {
                for _ in 0..200 {
                    let data: Vec<u8> = (0..length - parity).map(|_| rng.gen()).collect();
                    let clean = codeword(&code, &data);
                    let mut positions: Vec<usize> = (0..length).collect();
                    positions.shuffle(&mut rng);
                    let errors = (parity / 2 + 1).min(length);
                    let mut damaged = clean.clone();
                    for &i in &positions[..errors] {
                        damaged[i] ^= rng.gen_range(1..=255u8);
                    }
                    match code.decode(&mut damaged, &[]) {
                        Err(Uncorrectable) => {}
                        // A different valid codeword: possible, but it must really be one.
                        Ok(_) => {
                            assert!(code.syndromes(&damaged).iter().all(|&s| s == 0));
                            assert_ne!(damaged, clean);
                            miscorrected += 1;
                        }
                    }
                }
            }
            assert!(
                miscorrected <= allowed,
                "parity {parity}: {miscorrected} miscorrections out of 600"
            );
        }
    }

    #[test]
    fn rejects_invalid_input() {
        let code = Code::new(4);
        let mut word = codeword(&code, b"abc");
        word[0] ^= 1;
        assert_eq!(code.decode(&mut word.clone(), &[99]), Err(Uncorrectable));
        assert_eq!(
            code.decode(&mut word.clone(), &[0, 1, 2, 3, 4]),
            Err(Uncorrectable)
        );
        assert_eq!(code.decode(&mut [1, 2, 3, 4], &[]), Err(Uncorrectable));
        assert_eq!(code.decode(&mut vec![1; 256], &[]), Err(Uncorrectable));
        // Duplicate erasures count once.
        assert_eq!(code.decode(&mut word, &[0, 0, 0]), Ok(1));
        // Random garbage of every length never panics.
        let mut rng = StdRng::seed_from_u64(3);
        for length in 0..=256 {
            let mut garbage: Vec<u8> = (0..length).map(|_| rng.gen()).collect();
            let erasures: Vec<usize> = (0..rng.gen_range(0..6))
                .map(|_| rng.gen_range(0..300))
                .collect();
            let _ = code.decode(&mut garbage, &erasures);
        }
    }
}
