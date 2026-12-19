/// MBROLA's American English phonemes the viseme network learns, each with the index of its VRChat viseme; `_` is
/// silence.
pub const PHONEMES: [(&str, usize); 37] = [
    ("_", 0),
    ("p", 1), ("p_h", 1), ("b", 1), ("m", 1),
    ("f", 2), ("v", 2),
    ("T", 3), ("D", 3),
    ("t", 4), ("t_h", 4), ("d", 4), ("4", 4),
    ("k", 5), ("k_h", 5), ("g", 5),
    ("tS", 6), ("dZ", 6), ("S", 6), ("Z", 6),
    ("s", 7), ("z", 7),
    ("n", 8), ("l", 8), ("N", 8),
    ("r", 9), ("r=", 9),
    ("A", 10), ("V", 10), ("{", 10),
    ("E", 11),
    ("I", 12), ("i", 12), ("j", 12),
    ("O", 13),
    ("u", 14), ("U", 14),
];

pub fn viseme(phoneme: &str) -> Option<usize> {
    PHONEMES.iter().find(|(name, _)| *name == phoneme).map(|&(_, viseme)| viseme)
}

/// A `.pho` script's phonemes, each with its start and end in milliseconds.
pub fn segments(script: &str) -> Vec<(String, f64, f64)> {
    let mut at = 0.0;
    script
        .lines()
        .filter(|line| !line.trim().is_empty() && !line.starts_with(';'))
        .map(|line| {
            let mut fields = line.split_whitespace();
            let phoneme = fields.next().unwrap().to_string();
            let length: f64 = fields.next().and_then(|field| field.parse().ok()).expect("a phoneme's length in milliseconds");
            at += length;
            (phoneme, at - length, at)
        })
        .collect()
}
