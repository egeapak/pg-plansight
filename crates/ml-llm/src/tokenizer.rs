//! Minimal pure-Rust byte-level BPE tokenizer.
//!
//! Supports arbitrary byte-level vocabularies, ordered BPE merge rules, and
//! special control tokens (such as `<|bos|>`, `<|eos|>`, and `<|summarize|>`).

use hashbrown::HashMap;

/// Pure-Rust byte-level BPE encoder/decoder.
#[derive(Debug, Clone)]
pub struct BpeTokenizer {
    vocab: Vec<Vec<u8>>,
    byte_to_id: [u32; 256],
    merges: HashMap<(u32, u32), (usize, u32)>,
    special_tokens: Vec<(String, u32)>,
    bos_id: u32,
    eos_id: u32,
}

impl BpeTokenizer {
    /// Build a default byte-level tokenizer with 256 byte tokens and standard
    /// control tokens (`<|pad|>`, `<|bos|>`, `<|eos|>`, `<|summarize|>`).
    pub fn byte_level_default() -> Self {
        let mut vocab = Vec::with_capacity(260);
        vocab.push(b"<|pad|>".to_vec()); // 0
        vocab.push(b"<|bos|>".to_vec()); // 1
        vocab.push(b"<|eos|>".to_vec()); // 2
        vocab.push(b"<|summarize|>".to_vec()); // 3

        let mut byte_to_id = [0u32; 256];
        for (b, slot) in byte_to_id.iter_mut().enumerate() {
            let id = vocab.len() as u32;
            *slot = id;
            vocab.push(vec![b as u8]);
        }

        let special_tokens = vec![
            ("<|summarize|>".to_string(), 3),
            ("<|bos|>".to_string(), 1),
            ("<|eos|>".to_string(), 2),
            ("<|pad|>".to_string(), 0),
        ];

        Self {
            vocab,
            byte_to_id,
            merges: HashMap::new(),
            special_tokens,
            bos_id: 1,
            eos_id: 2,
        }
    }

    /// Construct a BPE tokenizer from an explicit vocabulary, ordered merge
    /// rules `(left_id, right_id, merged_id)`, and special token strings.
    pub fn from_vocab_and_merges(
        vocab: Vec<Vec<u8>>,
        merge_rules: &[(u32, u32, u32)],
        special_tokens: Vec<(String, u32)>,
        bos_id: u32,
        eos_id: u32,
    ) -> Self {
        let mut byte_to_id = [0u32; 256];
        for (id, bytes) in vocab.iter().enumerate() {
            if bytes.len() == 1 {
                byte_to_id[bytes[0] as usize] = id as u32;
            }
        }

        let mut merges = HashMap::with_capacity(merge_rules.len());
        for (rank, &(l, r, m)) in merge_rules.iter().enumerate() {
            merges.insert((l, r), (rank, m));
        }

        // Match longest special tokens first during encoding; drop empty tokens
        // to prevent infinite loops in `encode`.
        let mut sorted_specials: Vec<(String, u32)> = special_tokens
            .into_iter()
            .filter(|(tok, _)| !tok.is_empty())
            .collect();
        sorted_specials.sort_by_key(|b| std::cmp::Reverse(b.0.len()));

        Self {
            vocab,
            byte_to_id,
            merges,
            special_tokens: sorted_specials,
            bos_id,
            eos_id,
        }
    }

    #[inline]
    pub fn vocab_size(&self) -> usize {
        self.vocab.len()
    }

    #[inline]
    pub fn bos_id(&self) -> u32 {
        self.bos_id
    }

    #[inline]
    pub fn eos_id(&self) -> u32 {
        self.eos_id
    }

    /// Encode UTF-8 text into token IDs, optionally prepending BOS.
    pub fn encode(&self, text: &str, add_bos: bool) -> Vec<u32> {
        let mut out = Vec::with_capacity(text.len() + usize::from(add_bos));
        if add_bos {
            out.push(self.bos_id);
        }

        let mut pos = 0usize;
        while pos < text.len() {
            if let Some((tok_len, tok_id)) = self.match_special_at(&text[pos..]) {
                out.push(tok_id);
                pos += tok_len;
                continue;
            }

            // Advance until the next special token or end of string.
            let start = pos;
            pos += text[pos..].chars().next().map_or(1, char::len_utf8);
            while pos < text.len() && self.match_special_at(&text[pos..]).is_none() {
                pos += text[pos..].chars().next().map_or(1, char::len_utf8);
            }

            self.encode_bpe_segment(&text.as_bytes()[start..pos], &mut out);
        }

        out
    }

    /// Decode a sequence of token IDs back into a UTF-8 string (lossy on
    /// partial multi-byte sequences), omitting control/special tokens.
    pub fn decode(&self, tokens: &[u32]) -> String {
        let mut bytes = Vec::with_capacity(tokens.len() * 2);
        for &id in tokens {
            if id == self.bos_id
                || id == self.eos_id
                || self.special_tokens.iter().any(|&(_, sid)| sid == id)
            {
                continue;
            }
            if let Some(piece) = self.vocab.get(id as usize) {
                bytes.extend_from_slice(piece);
            }
        }
        String::from_utf8_lossy(&bytes).into_owned()
    }

    fn match_special_at(&self, s: &str) -> Option<(usize, u32)> {
        for (tok, id) in &self.special_tokens {
            if s.starts_with(tok.as_str()) {
                return Some((tok.len(), *id));
            }
        }
        None
    }

    fn encode_bpe_segment(&self, segment: &[u8], out: &mut Vec<u32>) {
        if segment.is_empty() {
            return;
        }
        let mut ids: Vec<u32> = segment
            .iter()
            .map(|&b| self.byte_to_id[b as usize])
            .collect();

        if !self.merges.is_empty() && ids.len() >= 2 {
            loop {
                let mut best_rank = usize::MAX;
                let mut best_idx = None;
                let mut best_merged = 0u32;

                for i in 0..ids.len() - 1 {
                    if let Some(&(rank, merged)) = self.merges.get(&(ids[i], ids[i + 1]))
                        && rank < best_rank
                    {
                        best_rank = rank;
                        best_idx = Some(i);
                        best_merged = merged;
                    }
                }

                let Some(idx) = best_idx else {
                    break;
                };
                ids[idx] = best_merged;
                ids.remove(idx + 1);
                if ids.len() < 2 {
                    break;
                }
            }
        }

        out.extend_from_slice(&ids);
    }
}
