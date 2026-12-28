//! `voice-vr visemes <MBROLA voices> <work dir> <weights.bin> <scripted dir>`: trains the viseme network on random
//! phoneme sequences MBROLA voices speak, then writes the scripted sequences the host's tests play and reports how the
//! network reads them. `vr/visemes/train.sh` runs it with MBROLA and SoX on the path.

use std::path::{Path, PathBuf};
use std::process::Command;

use voice_core::playback::RATE;
use voice_core::viseme::{best, Frames, Network, HIDDEN, INPUTS, NAMES};

use super::phonemes;
use crate::motion::Random;

fn unit(random: &mut Random) -> f64 {
    (random.bits() >> 11) as f64 / (1u64 << 53) as f64
}

fn range(random: &mut Random, low: f64, high: f64) -> f64 {
    low + (high - low) * unit(random)
}

fn pick<'a>(random: &mut Random, items: &[&'a str]) -> &'a str {
    items[(random.bits() % items.len() as u64) as usize]
}

fn normal(random: &mut Random) -> f64 {
    (-2.0 * unit(random).max(1e-12).ln()).sqrt() * (2.0 * std::f64::consts::PI * unit(random)).cos()
}

const VOICES: [&str; 24] = ["us1", "us2", "us3", "en1", "de1", "de2", "de3", "de4", "de5", "de6", "de7", "de8", "es1", "es2", "es3", "es4", "gr1", "gr2", "mx1", "mx2", "vz1", "it1", "it3", "it4"];

/// Silence, then the consonants and vowels the scripted sequences use.
const SCRIPTED: [&str; 27] = ["_", "p", "b", "m", "f", "v", "T", "D", "t", "d", "k", "g", "tS", "dZ", "S", "s", "z", "n", "l", "r", "A", "E", "I", "i", "O", "u", "U"];
const VOWELS: [&str; 10] = ["A", "V", "E", "{", "I", "i", "O", "u", "U", "r="];
const ONSETS: [&str; 26] = ["p", "p_h", "b", "m", "f", "v", "T", "D", "t", "t_h", "d", "k", "k_h", "g", "tS", "dZ", "S", "s", "z", "n", "l", "r", "j", "Z", "4", "N"];
const CODAS: [&str; 18] = ["p", "b", "m", "f", "v", "T", "D", "t", "d", "k", "g", "tS", "dZ", "S", "s", "z", "n", "l"];
const STOPS: [&str; 10] = ["p", "p_h", "b", "t", "t_h", "d", "k", "k_h", "g", "4"];

fn length(phoneme: &str, random: &mut Random) -> f64 {
    if phoneme == "_" {
        range(random, 80.0, 320.0)
    } else if VOWELS.contains(&phoneme) {
        range(random, 80.0, 230.0)
    } else if STOPS.contains(&phoneme) {
        range(random, 50.0, 110.0)
    } else {
        range(random, 60.0, 150.0)
    }
}

/// The symbol `voice` has for MBROLA's American English `phoneme`.
fn local(voice: &str, phoneme: &'static str) -> &'static str {
    let english: &[(&str, &'static str)] = &[("A", "A:"), ("E", "e"), ("i", "i:"), ("O", "O:"), ("u", "u:"), ("r=", "3:"), ("p_h", "p"), ("t_h", "t"), ("k_h", "k"), ("4", "t")];
    let german: &[(&str, &'static str)] = &[("A", "a:"), ("V", "a"), ("i", "i:"), ("u", "u:"), ("p_h", "p"), ("t_h", "t"), ("k_h", "k")];
    let southern: &[(&str, &'static str)] = &[("A", "a"), ("V", "a"), ("E", "e"), ("{", "e"), ("I", "i"), ("O", "o"), ("U", "u"), ("p_h", "p"), ("t_h", "t"), ("k_h", "k")];
    let table = match &voice[..2] {
        "us" => &[][..],
        "en" => english,
        "de" => german,
        _ => southern,
    };
    table.iter().find(|(from, _)| *from == phoneme).map_or(phoneme, |&(_, to)| to)
}

/// The phonemes `voice` speaks between open vowels without a diphone missing.
fn spoken(voices: &Path, voice: &str, work: &Path) -> Vec<&'static str> {
    let vowel = local(voice, "A");
    phonemes::PHONEMES
        .iter()
        .map(|&(phoneme, _)| phoneme)
        .filter(|&phoneme| phoneme != "_" && (!["r", "r="].contains(&phoneme) || ["us", "en"].contains(&&voice[..2])))
        .filter(|&phoneme| {
            let symbol = local(voice, phoneme);
            let pho = work.join(format!("probe-{voice}.pho"));
            std::fs::write(&pho, format!("_ 50\n{vowel} 100\n{symbol} 100\n{vowel} 100\n_ 50\n")).unwrap();
            let out = Command::new("mbrola").arg("-e").arg(voices.join(voice).join(voice)).arg(&pho).arg(work.join(format!("probe-{voice}.wav"))).output().unwrap();
            let warnings = String::from_utf8_lossy(&out.stderr).to_string() + &String::from_utf8_lossy(&out.stdout);
            out.status.success() && !warnings.lines().any(|line| line.contains("unknown") && line.split([' ', '-', ',']).any(|token| token == symbol))
        })
        .collect()
}

/// A sequence of syllables, with now and then a pause, as a `.pho` script with a pitch contour.
fn sequence(random: &mut Random, syllables: usize, onsets: &[&str], vowels: &[&str], codas: &[&str]) -> String {
    let mut phonemes: Vec<&str> = vec!["_"];
    for _ in 0..syllables {
        let count = [0, 1, 1, 1, 2][(random.bits() % 5) as usize];
        for _ in 0..count {
            phonemes.push(pick(random, onsets));
        }
        phonemes.push(pick(random, vowels));
        if unit(random) < 0.35 {
            phonemes.push(pick(random, codas));
        }
        if unit(random) < 0.2 {
            phonemes.push("_");
        }
    }
    phonemes.push("_");
    let base = range(random, 85.0, 240.0);
    let mut script = String::new();
    for phoneme in phonemes {
        let length = length(phoneme, random);
        if phoneme == "_" {
            script += &format!("_ {length:.0}\n");
        } else {
            let pitch = |random: &mut Random| base * (1.0 + 0.12 * normal(random)).clamp(0.7, 1.4);
            script += &format!("{phoneme} {length:.0} 10 {:.0} 90 {:.0}\n", pitch(random), pitch(random));
        }
    }
    script
}

/// MBROLA's speech of `script` in `voice`, as the overlay plays speech: mono floats at its rate.
fn speak(voices: &Path, voice: &str, script: &str, work: &Path, name: &str, speed: f64) -> Vec<f32> {
    let pho = work.join(format!("{name}.pho"));
    let wav = work.join(format!("{name}.wav"));
    let raw = work.join(format!("{name}.f32"));
    let spoken: String = script
        .lines()
        .map(|line| {
            let (phoneme, rest) = line.split_once(' ').unwrap();
            let phoneme = phonemes::PHONEMES.iter().find(|(p, _)| *p == phoneme).map_or(phoneme, |&(p, _)| local(voice, p));
            format!("{phoneme} {rest}\n")
        })
        .collect();
    std::fs::write(&pho, spoken).unwrap();
    let spoke = Command::new("mbrola").arg("-e").arg(voices.join(voice).join(voice)).arg(&pho).arg(&wav).output().unwrap();
    assert!(spoke.status.success(), "mbrola: {}", String::from_utf8_lossy(&spoke.stderr));
    let converted = Command::new("sox").arg(&wav).args(["-r", &RATE.to_string(), "-e", "floating-point", "-b", "32", "-c", "1", "-t", "raw"]).arg(&raw).args(["speed", &format!("{speed:.4}")]).status().unwrap();
    assert!(converted.success());
    voice_core::floats(&std::fs::read(&raw).unwrap()).collect()
}

/// `samples` through a random tilt of their spectrum, with a little noise under them.
fn coloured(samples: &[f32], gain: f32, random: &mut Random) -> Vec<f32> {
    let tilt = range(random, -0.6, 0.6) as f32;
    let noise = gain * 10f32.powf(range(random, -4.0, -2.3) as f32);
    let mut previous = 0.0;
    samples
        .iter()
        .map(|&sample| {
            let out = if tilt > 0.0 { sample + tilt * (sample - previous) } else { sample - tilt * previous };
            previous = sample;
            out + noise * normal(random) as f32
        })
        .collect()
}

/// Each frame's features with the viseme of the phoneme at its centre, and that phoneme.
fn examples(samples: &[f32], script: &str, gain: f32, speed: f64, colour: Option<&mut Random>, into: &mut Vec<(Vec<f32>, usize, String)>) {
    let segments: Vec<_> = phonemes::segments(script).into_iter().map(|(phoneme, start, end)| (phoneme, start / speed, end / speed)).collect();
    let scaled: Vec<f32> = samples.iter().map(|sample| sample * gain).collect();
    let scaled = match colour {
        Some(random) => coloured(&scaled, gain, random),
        None => scaled,
    };
    let mut frames = Frames::default();
    frames.push(&scaled, |inputs, centre| {
        let ms = centre as f64 * 1000.0 / RATE as f64;
        if let Some((phoneme, ..)) = segments.iter().find(|(_, start, end)| ms >= *start && ms < *end) {
            into.push((inputs.to_vec(), phonemes::viseme(phoneme).unwrap(), phoneme.clone()));
        }
    });
}

struct Adam {
    m: Vec<f32>,
    v: Vec<f32>,
}

impl Adam {
    fn new(size: usize) -> Adam {
        Adam { m: vec![0.0; size], v: vec![0.0; size] }
    }
    fn step(&mut self, weights: &mut [f32], gradient: &[f32], rate: f32, t: i32) {
        let (b1, b2) = (0.9f32, 0.999f32);
        for i in 0..weights.len() {
            self.m[i] = b1 * self.m[i] + (1.0 - b1) * gradient[i];
            self.v[i] = b2 * self.v[i] + (1.0 - b2) * gradient[i] * gradient[i];
            let m = self.m[i] / (1.0 - b1.powi(t));
            let v = self.v[i] / (1.0 - b2.powi(t));
            weights[i] -= rate * m / (v.sqrt() + 1e-8);
        }
    }
}

fn train(examples: &[(Vec<f32>, usize, String)], random: &mut Random, epochs: usize) -> Network {
    let count = examples.len() as f32;
    let mean: Vec<f32> = (0..INPUTS).map(|i| examples.iter().map(|e| e.0[i]).sum::<f32>() / count).collect();
    let spread: Vec<f32> = (0..INPUTS).map(|i| ((examples.iter().map(|e| (e.0[i] - mean[i]).powi(2)).sum::<f32>() / count).sqrt()).max(1e-3)).collect();
    let scale1 = (2.0 / INPUTS as f64).sqrt();
    let scale2 = (2.0 / HIDDEN as f64).sqrt();
    let mut network = Network {
        mean,
        spread,
        hidden: (0..HIDDEN * INPUTS).map(|_| (normal(random) * scale1) as f32).collect(),
        hidden_bias: vec![0.0; HIDDEN],
        out: (0..NAMES.len() * HIDDEN).map(|_| (normal(random) * scale2) as f32).collect(),
        out_bias: vec![0.0; NAMES.len()],
    };
    let normalized: Vec<Vec<f32>> = examples.iter().map(|example| network.normalized(&example.0)).collect();
    let mut counts = [0usize; NAMES.len()];
    for e in examples {
        counts[e.1] += 1;
    }
    let weight: Vec<f32> = counts.iter().map(|&c| if c == 0 { 0.0 } else { (count / (NAMES.len() as f32 * c as f32)).sqrt() }).collect();
    let mut adams = [Adam::new(network.hidden.len()), Adam::new(HIDDEN), Adam::new(network.out.len()), Adam::new(NAMES.len())];
    let mut order: Vec<usize> = (0..examples.len()).collect();
    let batch = 128;
    let mut t = 0;
    for epoch in 0..epochs {
        for i in (1..order.len()).rev() {
            order.swap(i, (random.bits() % (i as u64 + 1)) as usize);
        }
        let rate = 0.002 * 0.5f32.powf(epoch as f32 / (epochs as f32 / 4.0));
        let mut loss = 0.0;
        let (mut hidden, mut out) = (vec![0.0; HIDDEN], vec![0.0; NAMES.len()]);
        for chunk in order.chunks(batch) {
            let mut g = [vec![0.0f32; network.hidden.len()], vec![0.0; HIDDEN], vec![0.0; network.out.len()], vec![0.0; NAMES.len()]];
            for &index in chunk {
                let x = &normalized[index];
                let label = examples[index].1;
                network.forward(x, &mut hidden, &mut out);
                let top = out.iter().cloned().fold(f32::MIN, f32::max);
                let sum: f32 = out.iter().map(|o| (o - top).exp()).sum();
                let w = weight[label] / chunk.len() as f32;
                loss += -((out[label] - top).exp() / sum).ln() * weight[label];
                let dout: Vec<f32> = (0..NAMES.len()).map(|o| ((out[o] - top).exp() / sum - if o == label { 1.0 } else { 0.0 }) * w).collect();
                let mut dhidden = vec![0.0; HIDDEN];
                for o in 0..NAMES.len() {
                    g[3][o] += dout[o];
                    for h in 0..HIDDEN {
                        g[2][o * HIDDEN + h] += dout[o] * hidden[h];
                        dhidden[h] += dout[o] * network.out[o * HIDDEN + h];
                    }
                }
                for h in 0..HIDDEN {
                    if hidden[h] <= 0.0 {
                        continue;
                    }
                    g[1][h] += dhidden[h];
                    let row = &mut g[0][h * INPUTS..(h + 1) * INPUTS];
                    for (slot, value) in row.iter_mut().zip(x) {
                        *slot += dhidden[h] * value;
                    }
                }
            }
            t += 1;
            adams[0].step(&mut network.hidden, &g[0], rate, t);
            adams[1].step(&mut network.hidden_bias, &g[1], rate, t);
            adams[2].step(&mut network.out, &g[2], rate, t);
            adams[3].step(&mut network.out_bias, &g[3], rate, t);
        }
        eprintln!("epoch {epoch}: loss {:.4}", loss / count);
    }
    network
}

/// Each phoneme the scripted sequences use, with how far its own viseme leads the next most frequent over its frames.
fn margins(scores: &[([f32; NAMES.len()], usize, &str)], bias: &[f32; NAMES.len()]) -> Vec<(String, f64)> {
    let mut by: std::collections::BTreeMap<&str, ([usize; NAMES.len()], usize)> = Default::default();
    for (score, label, phoneme) in scores {
        let shifted: Vec<f32> = score.iter().zip(bias).map(|(score, bias)| score + bias).collect();
        by.entry(phoneme).or_insert(([0; NAMES.len()], *label)).0[best(&shifted)] += 1;
    }
    by.into_iter()
        .filter(|(phoneme, _)| SCRIPTED.contains(phoneme))
        .map(|(phoneme, (counts, own))| {
            let total = counts.iter().sum::<usize>() as f64;
            let other = (0..NAMES.len()).filter(|&v| v != own).map(|v| counts[v]).max().unwrap();
            (phoneme.to_owned(), (counts[own] as f64 - other as f64) / total)
        })
        .collect()
}

/// Shifts the output biases so that over `examples` the phoneme whose own viseme leads least leads by the most.
fn calibrate(network: &mut Network, examples: &[&(Vec<f32>, usize, String)]) {
    let scores: Vec<([f32; NAMES.len()], usize, &str)> = examples.iter().step_by(3).map(|(inputs, label, phoneme)| (network.scores(inputs), *label, phoneme.as_str())).collect();
    let objective = |bias: &[f32; NAMES.len()]| {
        let margins = margins(&scores, bias);
        let least = margins.iter().map(|(_, margin)| *margin).fold(f64::MAX, f64::min);
        least + 0.01 * margins.iter().map(|(_, margin)| margin).sum::<f64>() / margins.len() as f64
    };
    let mut bias = [0.0f32; NAMES.len()];
    let mut most = objective(&bias);
    for step in [1.0f32, 0.5, 0.25, 0.1] {
        let mut improved = true;
        while improved {
            improved = false;
            for class in 0..NAMES.len() {
                for sign in [-1.0, 1.0] {
                    let mut trial = bias;
                    trial[class] += sign * step;
                    let value = objective(&trial);
                    if value > most + 1e-9 {
                        (most, bias, improved) = (value, trial, true);
                    }
                }
            }
        }
    }
    eprintln!("calibrated biases {bias:?}: least margin {most:.3}");
    for (worst, margin) in margins(&scores, &bias).iter().filter(|(_, margin)| *margin < 0.15) {
        eprintln!("  {worst} leads by {margin:.3}");
    }
    for (slot, shift) in network.out_bias.iter_mut().zip(bias) {
        *slot += shift;
    }
}

/// The network as `Network::read` reads it.
fn bytes(network: &Network) -> Vec<u8> {
    [&network.mean, &network.spread, &network.hidden, &network.hidden_bias, &network.out, &network.out_bias].iter().flat_map(|part| part.iter()).flat_map(|value| value.to_le_bytes()).collect()
}

/// Frame accuracy and each phoneme's most frequent viseme over `examples`.
fn report(network: &Network, examples: &[(Vec<f32>, usize, String)]) {
    let mut right = 0;
    let mut by: std::collections::BTreeMap<String, [usize; NAMES.len()]> = Default::default();
    for (inputs, label, phoneme) in examples {
        let shown = best(&network.scores(inputs));
        right += (shown == *label) as usize;
        by.entry(phoneme.clone()).or_default()[shown] += 1;
    }
    eprintln!("frames right {:.3} of {}", right as f64 / examples.len() as f64, examples.len());
    for (phoneme, counts) in by {
        let own = phonemes::viseme(&phoneme).unwrap();
        let top = (0..NAMES.len()).max_by_key(|&v| counts[v]).unwrap();
        let total: usize = counts.iter().sum();
        eprintln!("{phoneme:>4} {:>3}: own {:.2} top {} {}", NAMES[own], counts[own] as f64 / total as f64, NAMES[top], if top == own { "" } else { "MISS" });
    }
}

pub fn run(args: &[String]) -> Result<(), String> {
    let [voices, work, out, scripted] = args else { return Err("usage: voice-vr visemes <MBROLA voices> <work dir> <weights.bin> <scripted dir>".into()) };
    let (voices, work) = (PathBuf::from(voices), PathBuf::from(work));
    std::fs::create_dir_all(&work).unwrap();
    let sequences: usize = std::env::var("VISEME_SEQUENCES").ok().and_then(|value| value.parse().ok()).unwrap_or(500);
    let epochs: usize = std::env::var("VISEME_EPOCHS").ok().and_then(|value| value.parse().ok()).unwrap_or(20);
    let held: Vec<String> = std::env::var("VISEME_HELD_OUT").unwrap_or_default().split_whitespace().map(str::to_owned).collect();
    let mut random = Random(0x5eed_1234_abcd_0001);
    let (mut training, mut held_out) = (Vec::new(), Vec::new());
    let mut plainly = Vec::new();
    for voice in VOICES {
        let has = spoken(&voices, voice, &work);
        eprintln!("{voice} speaks {}", has.join(" "));
        let spoken = |set: &[&'static str]| set.iter().copied().filter(|p| has.contains(p)).collect::<Vec<&str>>();
        let (onsets, vowels, codas) = (spoken(&ONSETS), spoken(&VOWELS), spoken(&CODAS));
        if vowels.len() < 3 || onsets.len() < 10 {
            continue;
        }
        let count = if ["us", "en"].contains(&&voice[..2]) { sequences } else { sequences / 3 };
        let american = voice.starts_with("us");
        for index in 0..count {
            let script = if american && index % 2 == 0 { sequence(&mut random, 6, &SCRIPTED[1..20], &SCRIPTED[20..], &SCRIPTED[1..20]) } else { sequence(&mut random, 6, &onsets, &vowels, &codas) };
            let plain = american && index % 3 == 0;
            let speed = if plain { 1.0 } else { range(&mut random, 0.82, 1.22) };
            let samples = speak(&voices, voice, &script, &work, &format!("{voice}-{index}"), speed);
            let gain = 10f32.powf(range(&mut random, -0.6, 0.4) as f32);
            let colour = (!plain).then_some(&mut random);
            if held.iter().any(|h| h == voice) {
                examples(&samples, &script, gain, speed, colour, &mut held_out);
            } else {
                examples(&samples, &script, gain, speed, colour, &mut training);
                plainly.resize(training.len(), plain);
            }
        }
    }
    let mut network = train(&training, &mut random, epochs);
    let tuned: Vec<_> = training.iter().zip(&plainly).filter(|(_, plain)| **plain).map(|(example, _)| example).collect();
    calibrate(&mut network, &tuned);
    eprintln!("training:");
    report(&network, &training);
    if !held_out.is_empty() {
        eprintln!("held out {held:?}:");
        report(&network, &held_out);
    }
    std::fs::write(out, bytes(&network)).map_err(|error| format!("{out}: {error}"))?;
    let scripted = PathBuf::from(scripted);
    std::fs::create_dir_all(&scripted).unwrap();
    let (core, vowels) = (&SCRIPTED[1..20], &SCRIPTED[20..]);
    let mut random = Random(0x0dd_5c41_97ed_0002);
    for index in 0..2 {
        std::fs::write(scripted.join(format!("{index}.pho")), sequence(&mut random, 50, core, vowels, core)).unwrap();
    }
    let mut played = Vec::new();
    for voice in ["us1", "us2", "us3"] {
        for index in 0..2 {
            let script = std::fs::read_to_string(scripted.join(format!("{index}.pho"))).unwrap();
            let samples = speak(&voices, voice, &script, &work, &format!("scripted-{voice}-{index}"), 1.0);
            examples(&samples, &script, 1.0, 1.0, None, &mut played);
        }
    }
    eprintln!("scripted:");
    report(&network, &played);
    Ok(())
}
