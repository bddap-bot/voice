//! The training of the network that hears visemes (`voice_core::viseme`), and its check on scripted speech.

mod phonemes;
pub mod train;

#[cfg(test)]
mod tests {
    use super::*;
    use voice_core::playback::{Playback, RATE};
    use voice_core::viseme::NAMES;

    /// Each 10 ms pull's viseme with the time in the script of the last sample it played, for a script's speech played as a
    /// phrase of a reply is.
    fn played(samples: &[f32]) -> Vec<(f64, usize)> {
        let mut playback = Playback::default();
        playback.push(samples);
        let mut played = 0;
        let mut readings = Vec::new();
        while played < samples.len() {
            played += playback.pull(&mut [0.0; RATE as usize / 100]);
            readings.push(((played - 1) as f64 * 1000.0 / RATE as f64, playback.mouth().viseme));
        }
        readings
    }

    #[test]
    fn scripted_phonemes_played_reach_every_viseme_each_by_its_own_sounds() {
        let directory = std::env::var("VOICE_VR_PHONEMES").expect("VOICE_VR_PHONEMES names the scripted phonemes spoken; the Nix check sets it");
        let scripts = [include_str!("../visemes/scripted/0.pho"), include_str!("../visemes/scripted/1.pho")];
        let mut by_phoneme: std::collections::BTreeMap<String, [usize; NAMES.len()]> = Default::default();
        let mut reached = [false; NAMES.len()];
        let mut delays = Vec::new();
        for voice in ["us1", "us2", "us3"] {
            for (index, script) in scripts.iter().enumerate() {
                let path = format!("{directory}/{voice}-{index}.f32");
                let samples: Vec<f32> = voice_core::floats(&std::fs::read(&path).unwrap_or_else(|error| panic!("{path}: {error}"))).collect();
                let segments = phonemes::segments(script);
                let readings = played(&samples);
                for &(at, viseme) in &readings {
                    reached[viseme] = true;
                    if let Some((phoneme, ..)) = segments.iter().find(|(_, start, end)| at >= *start && at < *end) {
                        by_phoneme.entry(phoneme.clone()).or_default()[viseme] += 1;
                    }
                }
                // A phoneme after one of the same viseme has no change of viseme to time.
                for pair in segments.windows(2) {
                    let (before, (phoneme, start, end)) = (phonemes::viseme(&pair[0].0).unwrap(), &pair[1]);
                    let own = phonemes::viseme(phoneme).unwrap();
                    if own == 0 || own == before {
                        continue;
                    }
                    let shown = readings.iter().find(|&&(at, viseme)| at >= start - 100.0 && at < *end && viseme == own);
                    delays.push(shown.map(|&(at, _)| at - start));
                }
            }
        }
        let mut missed = Vec::new();
        for (phoneme, counts) in &by_phoneme {
            let own = phonemes::viseme(phoneme).unwrap();
            let total: usize = counts.iter().sum();
            let (top, _) = counts.iter().enumerate().filter(|&(viseme, _)| viseme != own).max_by_key(|&(_, count)| count).unwrap();
            eprintln!("{phoneme:>3} {:>3}: {:.2} of {total} frames, next {} {:.2}", NAMES[own], counts[own] as f64 / total as f64, NAMES[top], counts[top] as f64 / total as f64);
            if counts[own] <= counts[top] {
                missed.push(format!("{phoneme} shows {} more than {}", NAMES[top], NAMES[own]));
            }
        }
        let mut shown: Vec<f64> = delays.iter().flatten().copied().collect();
        assert!(!shown.is_empty(), "no phoneme ever shows its own viseme");
        shown.sort_by(f64::total_cmp);
        let at = |fraction: f64| shown[((shown.len() - 1) as f64 * fraction).round() as usize];
        eprintln!("delay from a phoneme's onset to its viseme: {} of {} shown, median {:.0} ms, 10th percentile {:.0} ms, 90th {:.0} ms", shown.len(), delays.len(), at(0.5), at(0.1), at(0.9));
        let unreached: Vec<&str> = NAMES.iter().zip(reached).filter(|(_, reached)| !reached).map(|(name, _)| *name).collect();
        assert!(unreached.is_empty(), "never reached: {unreached:?}");
        assert!(missed.is_empty(), "{missed:?}");
        assert!(at(0.5).abs() <= 60.0, "a viseme shows within 60 ms of its sound's onset: median {:.0} ms", at(0.5));
    }
}
