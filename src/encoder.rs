//! Reed-Solomon encoder over GF(2^8). Translated from `New`, `Encode`,
//! `Verify`, `Reconstruct`, and `codeSomeShards` in klauspost's
//! [`reedsolomon.go`](https://github.com/klauspost/reedsolomon/blob/master/reedsolomon.go).
//! Omits the streaming API and the inversion-tree cache; Sia only needs the
//! synchronous, in-memory codec.

use crate::error::{Error, Result};
use crate::galois::{mul_slice, mul_slice_xor};
use crate::matrix::Matrix;

/// Reed-Solomon encoder.
#[derive(Debug)]
pub struct ReedSolomon {
    data_shards: usize,
    parity_shards: usize,
    matrix: Matrix,
}

impl ReedSolomon {
    /// Vandermonde encoding matrix. Wire-compatible with klauspost's `New()`.
    pub fn new(data_shards: usize, parity_shards: usize) -> Result<Self> {
        let total = check_counts(data_shards, parity_shards)?;
        Ok(Self::with_matrix(
            data_shards,
            parity_shards,
            Matrix::vandermonde_encoding(data_shards, total)?,
        ))
    }

    /// Cauchy encoding matrix. Same algebraic guarantees as [`new`](Self::new)
    /// but produces different parity bytes; not wire-compatible.
    pub fn new_cauchy(data_shards: usize, parity_shards: usize) -> Result<Self> {
        let total = check_counts(data_shards, parity_shards)?;
        Ok(Self::with_matrix(
            data_shards,
            parity_shards,
            Matrix::cauchy(data_shards, total),
        ))
    }

    fn with_matrix(data_shards: usize, parity_shards: usize, matrix: Matrix) -> Self {
        Self {
            data_shards,
            parity_shards,
            matrix,
        }
    }

    fn parity_rows(&self) -> Vec<&[u8]> {
        (self.data_shards..self.total_shards())
            .map(|r| self.matrix.row(r))
            .collect()
    }

    #[inline]
    pub fn data_shards(&self) -> usize {
        self.data_shards
    }

    #[inline]
    pub fn parity_shards(&self) -> usize {
        self.parity_shards
    }

    #[inline]
    pub fn total_shards(&self) -> usize {
        self.data_shards + self.parity_shards
    }

    /// Encodes parity shards in-place. `shards` must have length
    /// `total_shards()`; the last `parity_shards` slots are overwritten.
    pub fn encode<T>(&self, shards: &mut [T]) -> Result<()>
    where
        T: AsRef<[u8]> + AsMut<[u8]>,
    {
        let shard_size = check_shards(shards, self.total_shards())?;
        if self.parity_shards == 0 {
            return Ok(());
        }

        let (inputs, outputs) = shards.split_at_mut(self.data_shards);
        let input_slices: Vec<&[u8]> = inputs
            .iter()
            .map(|s| {
                let s = s.as_ref();
                &s[..shard_size]
            })
            .collect();
        let output_slices: Vec<&mut [u8]> = outputs
            .iter_mut()
            .map(|s| &mut s.as_mut()[..shard_size])
            .collect();

        code_some_shards(&self.parity_rows(), &input_slices, output_slices);
        Ok(())
    }

    /// Returns `true` iff the parity shards match a re-encode of the data.
    pub fn verify<T>(&self, shards: &[T]) -> Result<bool>
    where
        T: AsRef<[u8]>,
    {
        let shard_size = check_shards(shards, self.total_shards())?;
        if self.parity_shards == 0 {
            return Ok(true);
        }

        let input_slices: Vec<&[u8]> = shards[..self.data_shards]
            .iter()
            .map(|s| &s.as_ref()[..shard_size])
            .collect();
        let expected: Vec<&[u8]> = shards[self.data_shards..]
            .iter()
            .map(|s| &s.as_ref()[..shard_size])
            .collect();

        let mut scratch: Vec<Vec<u8>> = (0..self.parity_shards)
            .map(|_| vec![0u8; shard_size])
            .collect();
        {
            let scratch_refs: Vec<&mut [u8]> =
                scratch.iter_mut().map(|s| s.as_mut_slice()).collect();
            code_some_shards(&self.parity_rows(), &input_slices, scratch_refs);
        }

        Ok(scratch.iter().zip(expected).all(|(a, b)| a.as_slice() == b))
    }

    /// Reconstructs all missing (`None`) shards in place. Present shards
    /// must have matching length. Mirrors klauspost's `Reconstruct`.
    pub fn reconstruct(&self, shards: &mut [Option<Vec<u8>>]) -> Result<()> {
        self.reconstruct_inner(shards, false)
    }

    /// Like [`reconstruct`](Self::reconstruct) but leaves missing parity
    /// shards as `None`. Mirrors klauspost's `ReconstructData`.
    pub fn reconstruct_data(&self, shards: &mut [Option<Vec<u8>>]) -> Result<()> {
        self.reconstruct_inner(shards, true)
    }

    /// Rebuilds shards into buffers provided by the caller, without allocating
    /// or copying any shard.
    ///
    /// Both slices must have length [`total_shards()`](Self::total_shards).
    /// `shards` holds the shards that are present, at least
    /// [`data_shards()`](Self::data_shards) of them. Every shard with a buffer
    /// in `outputs` is rebuilt, data or parity, and no others. In particular,
    /// parity can be rebuilt without rebuilding missing data. Buffers must be as
    /// long as the shards. Their previous contents do not matter, and they are
    /// not written to if an error is returned.
    ///
    /// ```
    /// use sia_reed_solomon::ReedSolomon;
    ///
    /// let rs = ReedSolomon::new(2, 1)?;
    /// let mut shards = [*b"some", *b"data", [0; 4]];
    /// rs.encode(&mut shards)?;
    ///
    /// let present = [None, Some(&shards[1]), Some(&shards[2])];
    /// let mut rebuilt = [0; 4];
    /// rs.reconstruct_into(&present, &mut [Some(&mut rebuilt[..]), None, None])?;
    /// assert_eq!(&rebuilt, b"some");
    /// # Ok::<(), sia_reed_solomon::Error>(())
    /// ```
    pub fn reconstruct_into<I, O>(
        &self,
        shards: &[Option<I>],
        outputs: &mut [Option<O>],
    ) -> Result<()>
    where
        I: AsRef<[u8]>,
        O: AsMut<[u8]>,
    {
        let shard_size = self.check_present(shards)?;
        if outputs.len() != self.total_shards() {
            return Err(Error::WrongShardCount {
                expected: self.total_shards(),
                actual: outputs.len(),
            });
        }

        let (wanted, output_slices): (Vec<usize>, Vec<&mut [u8]>) = outputs
            .iter_mut()
            .enumerate()
            .filter_map(|(i, o)| Some((i, o.as_mut()?.as_mut())))
            .unzip();
        if output_slices.iter().any(|o| o.len() != shard_size) {
            return Err(Error::ShardSizeMismatch);
        }
        if wanted.is_empty() {
            return Ok(());
        }

        let (sources, input_slices): (Vec<usize>, Vec<&[u8]>) = shards
            .iter()
            .enumerate()
            .filter_map(|(i, s)| Some((i, s.as_ref()?.as_ref())))
            .take(self.data_shards)
            .unzip();

        // Rows of the encoding matrix express shards in terms of the data. If
        // the sources are not exactly the data shards, multiplying by the
        // inverse of their own k-by-k block expresses them in terms of the
        // sources. The inverse is recomputed on every call; klauspost caches it.
        let mut rows = self.matrix.select_rows(&wanted);
        if sources.last() != Some(&(self.data_shards - 1)) {
            rows = rows.multiply(&self.matrix.select_rows(&sources).invert()?)?;
        }
        let coeff_rows: Vec<&[u8]> = (0..wanted.len()).map(|r| rows.row(r)).collect();
        code_some_shards(&coeff_rows, &input_slices, output_slices);
        Ok(())
    }

    fn reconstruct_inner(&self, shards: &mut [Option<Vec<u8>>], data_only: bool) -> Result<()> {
        let shard_size = self.check_present(shards)?;
        let end = if data_only {
            self.data_shards
        } else {
            self.total_shards()
        };
        let mut outputs: Vec<Option<Vec<u8>>> = shards
            .iter()
            .enumerate()
            .map(|(i, s)| (i < end && s.is_none()).then(|| vec![0u8; shard_size]))
            .collect();
        self.reconstruct_into(shards, &mut outputs)?;
        for (shard, output) in shards.iter_mut().zip(outputs) {
            if output.is_some() {
                *shard = output;
            }
        }
        Ok(())
    }

    /// Checks that there are enough shards to rebuild the others. Returns
    /// their size.
    fn check_present<T: AsRef<[u8]>>(&self, shards: &[Option<T>]) -> Result<usize> {
        if shards.len() != self.total_shards() {
            return Err(Error::WrongShardCount {
                expected: self.total_shards(),
                actual: shards.len(),
            });
        }
        let present: Vec<&[u8]> = shards.iter().flatten().map(|s| s.as_ref()).collect();
        let too_few = Error::TooFewShards {
            present: present.len(),
            needed: self.data_shards,
        };
        let Some(shard_size) = present.first().map(|s| s.len()) else {
            return Err(too_few);
        };
        if shard_size == 0 {
            return Err(Error::EmptyShard);
        }
        if present.iter().any(|s| s.len() != shard_size) {
            return Err(Error::ShardSizeMismatch);
        }
        if present.len() < self.data_shards {
            return Err(too_few);
        }
        Ok(shard_size)
    }
}

/// Working-set block. Sized to fit one block per shard plus MUL_TABLE in L2;
/// must be a multiple of the 64-byte cacheline.
const BLOCK_SIZE: usize = 32 * 1024;
const _: () = assert!(
    BLOCK_SIZE.is_multiple_of(64),
    "BLOCK_SIZE must be a multiple of 64"
);

/// Cache-blocked port of klauspost's `codeSomeShards`. For each output row r,
/// outputs[r] = sum over c of matrix_rows[r][c] * inputs[c] in GF(2^8).
fn code_some_shards(matrix_rows: &[&[u8]], inputs: &[&[u8]], outputs: Vec<&mut [u8]>) {
    if outputs.is_empty() {
        return;
    }
    let len = inputs.first().map(|s| s.len()).unwrap_or(0);
    if len == 0 {
        return;
    }

    #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
    {
        let n_blocks = len.div_ceil(BLOCK_SIZE);
        let n_threads = rayon::current_num_threads().max(1);
        if n_blocks >= n_threads {
            code_some_shards_blocked_par(matrix_rows, inputs, outputs, len);
            return;
        }
        // Row-major fallback when blocks alone don't fill the thread pool.
        if outputs.len() > 1 && n_blocks * outputs.len() >= n_threads * 2 {
            code_some_shards_rows_par(matrix_rows, inputs, outputs);
            return;
        }
    }

    #[cfg(not(any(
        all(feature = "parallel", not(target_arch = "wasm32")),
        feature = "simd"
    )))]
    return process_block(matrix_rows, inputs, outputs);

    #[cfg(any(
        all(feature = "parallel", not(target_arch = "wasm32")),
        feature = "simd"
    ))]
    return code_some_shards_blocked_seq(matrix_rows, inputs, outputs, len);
}

#[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
fn code_some_shards_rows_par(matrix_rows: &[&[u8]], inputs: &[&[u8]], outputs: Vec<&mut [u8]>) {
    use rayon::prelude::*;
    outputs.into_par_iter().enumerate().for_each(|(r, out)| {
        let coeffs = core::slice::from_ref(&matrix_rows[r]);
        let mut start = 0;
        while start < out.len() {
            let end = (start + BLOCK_SIZE).min(out.len());
            let in_block: Vec<&[u8]> = inputs.iter().map(|s| &s[start..end]).collect();
            let mut out_block: [&mut [u8]; 1] = [&mut out[start..end]];
            process_block(coeffs, &in_block, &mut out_block[..]);
            start = end;
        }
    });
}

#[cfg(any(
    all(feature = "parallel", not(target_arch = "wasm32")),
    feature = "simd"
))]
fn code_some_shards_blocked_seq(
    matrix_rows: &[&[u8]],
    inputs: &[&[u8]],
    mut outputs: Vec<&mut [u8]>,
    len: usize,
) {
    let mut start = 0;
    while start < len {
        let end = (start + BLOCK_SIZE).min(len);
        let in_block: Vec<&[u8]> = inputs.iter().map(|s| &s[start..end]).collect();
        let mut out_block: Vec<&mut [u8]> =
            outputs.iter_mut().map(|o| &mut o[start..end]).collect();
        process_block(matrix_rows, &in_block, &mut out_block);
        start = end;
    }
}

#[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
fn code_some_shards_blocked_par(
    matrix_rows: &[&[u8]],
    inputs: &[&[u8]],
    mut outputs: Vec<&mut [u8]>,
    len: usize,
) {
    use rayon::prelude::*;

    let n_blocks = len.div_ceil(BLOCK_SIZE);
    let n_outputs = outputs.len();

    // Transpose to [block][output] so each rayon task owns one block of every
    // output shard.
    let mut chunked: Vec<Vec<&mut [u8]>> = (0..n_blocks)
        .map(|_| Vec::with_capacity(n_outputs))
        .collect();
    for out in outputs.iter_mut() {
        for (i, chunk) in out.chunks_mut(BLOCK_SIZE).enumerate() {
            chunked[i].push(chunk);
        }
    }

    chunked
        .into_par_iter()
        .enumerate()
        .for_each(|(block_idx, mut block_outs)| {
            let start = block_idx * BLOCK_SIZE;
            let end = start + block_outs[0].len();
            let in_block: Vec<&[u8]> = inputs.iter().map(|s| &s[start..end]).collect();
            process_block(matrix_rows, &in_block, &mut block_outs);
        });
}

/// Process one block. Callers pre-slice so every input and output here has
/// the same length.
#[inline(always)]
fn process_block<'a, O: AsMut<[&'a mut [u8]]>>(
    matrix_rows: &[&[u8]],
    inputs: &[&[u8]],
    mut outputs: O,
) {
    let outs = outputs.as_mut();
    if let Some(first) = inputs.first() {
        let len = first.len();
        assert!(
            inputs.iter().all(|s| s.len() == len) && outs.iter().all(|s| s.len() == len),
            "process_block requires every input and output to have the same length"
        );
    }

    for (r, out_chunk) in outs.iter_mut().enumerate() {
        let coeffs = &matrix_rows[r];
        let mut wrote = false;
        for (c, &in_chunk) in inputs.iter().enumerate() {
            let coeff = coeffs[c];
            if coeff == 0 {
                continue;
            }
            if !wrote {
                mul_slice(coeff, in_chunk, out_chunk);
                wrote = true;
            } else {
                mul_slice_xor(coeff, in_chunk, out_chunk);
            }
        }
        if !wrote {
            out_chunk.fill(0);
        }
    }
}

fn check_counts(data_shards: usize, parity_shards: usize) -> Result<usize> {
    if data_shards == 0 || data_shards + parity_shards > 256 {
        return Err(Error::InvalidShardCounts {
            data: data_shards,
            parity: parity_shards,
        });
    }
    Ok(data_shards + parity_shards)
}

fn check_shards<T: AsRef<[u8]>>(shards: &[T], expected: usize) -> Result<usize> {
    if shards.len() != expected {
        return Err(Error::WrongShardCount {
            expected,
            actual: shards.len(),
        });
    }
    let size = shards[0].as_ref().len();
    if size == 0 {
        return Err(Error::EmptyShard);
    }
    for s in &shards[1..] {
        if s.as_ref().len() != size {
            return Err(Error::ShardSizeMismatch);
        }
    }
    Ok(size)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_arch = "wasm32")]
    use wasm_bindgen_test::wasm_bindgen_test as test;

    fn rand_shard(seed: u8, len: usize) -> Vec<u8> {
        // Deterministic, no rand dep needed.
        (0..len)
            .map(|i| seed.wrapping_mul(31).wrapping_add(i as u8))
            .collect()
    }

    // Verbatim port of klauspost's
    // [`TestOneEncode`](https://github.com/klauspost/reedsolomon/blob/master/reedsolomon_test.go).
    #[test]
    fn klauspost_one_encode_golden() {
        let rs = ReedSolomon::new(5, 5).unwrap();
        let mut shards: Vec<Vec<u8>> = vec![
            vec![0, 1],
            vec![4, 5],
            vec![2, 3],
            vec![6, 7],
            vec![8, 9],
            vec![0, 0],
            vec![0, 0],
            vec![0, 0],
            vec![0, 0],
            vec![0, 0],
        ];
        rs.encode(&mut shards).unwrap();
        assert_eq!(shards[5], vec![12, 13], "parity shard 0 (#5) mismatch");
        assert_eq!(shards[6], vec![10, 11], "parity shard 1 (#6) mismatch");
        assert_eq!(shards[7], vec![14, 15], "parity shard 2 (#7) mismatch");
        assert_eq!(shards[8], vec![90, 91], "parity shard 3 (#8) mismatch");
        assert_eq!(shards[9], vec![94, 95], "parity shard 4 (#9) mismatch");
    }

    #[test]
    fn encode_then_verify() {
        let rs = ReedSolomon::new(4, 3).unwrap();
        let mut shards: Vec<Vec<u8>> = (0..7)
            .map(|i| {
                if i < 4 {
                    rand_shard(i + 1, 128)
                } else {
                    vec![0u8; 128]
                }
            })
            .collect();
        rs.encode(&mut shards).unwrap();
        assert!(rs.verify(&shards).unwrap());
    }

    #[test]
    fn verify_fails_after_corruption() {
        let rs = ReedSolomon::new(4, 3).unwrap();
        const TOTAL: usize = 7;
        const SIZE: usize = 32;
        let mut shards: Vec<Vec<u8>> = (0..TOTAL)
            .map(|i| {
                if i < 4 {
                    rand_shard((i + 1) as u8, SIZE)
                } else {
                    vec![0u8; SIZE]
                }
            })
            .collect();
        rs.encode(&mut shards).unwrap();
        assert!(
            rs.verify(&shards).unwrap(),
            "freshly encoded shards must verify"
        );

        for shard_idx in 0..TOTAL {
            for byte_idx in 0..SIZE {
                shards[shard_idx][byte_idx] ^= 0xFF;
                assert!(
                    !rs.verify(&shards).unwrap(),
                    "verify accepted corruption at shard={shard_idx} byte={byte_idx}"
                );
                shards[shard_idx][byte_idx] ^= 0xFF;
            }
        }
        assert!(
            rs.verify(&shards).unwrap(),
            "unflipped shards must still verify"
        );
    }

    #[test]
    fn reconstruct_one_missing_data() {
        let rs = ReedSolomon::new(4, 3).unwrap();
        let mut shards: Vec<Vec<u8>> = (0..7)
            .map(|i| {
                if i < 4 {
                    rand_shard(i + 1, 64)
                } else {
                    vec![0u8; 64]
                }
            })
            .collect();
        rs.encode(&mut shards).unwrap();
        let original = shards.clone();

        let mut opt: Vec<Option<Vec<u8>>> = shards.into_iter().map(Some).collect();
        opt[2] = None;
        rs.reconstruct(&mut opt).unwrap();
        let rebuilt: Vec<Vec<u8>> = opt.into_iter().map(|s| s.unwrap()).collect();
        assert_eq!(rebuilt, original);
    }

    #[test]
    fn reconstruct_max_failures() {
        // Recover from `parity_shards` total drops (mix of data and parity).
        let rs = ReedSolomon::new(5, 3).unwrap();
        let mut shards: Vec<Vec<u8>> = (0..8)
            .map(|i| {
                if i < 5 {
                    rand_shard(i + 1, 200)
                } else {
                    vec![0u8; 200]
                }
            })
            .collect();
        rs.encode(&mut shards).unwrap();
        let original = shards.clone();

        let mut opt: Vec<Option<Vec<u8>>> = shards.into_iter().map(Some).collect();
        opt[1] = None;
        opt[6] = None;
        opt[7] = None;
        rs.reconstruct(&mut opt).unwrap();
        let rebuilt: Vec<Vec<u8>> = opt.into_iter().map(|s| s.unwrap()).collect();
        assert_eq!(rebuilt, original);
    }

    #[test]
    fn reconstruct_too_few_shards() {
        let rs = ReedSolomon::new(4, 2).unwrap();
        let mut shards: Vec<Vec<u8>> = (0..6)
            .map(|i| {
                if i < 4 {
                    rand_shard(i + 1, 16)
                } else {
                    vec![0u8; 16]
                }
            })
            .collect();
        rs.encode(&mut shards).unwrap();
        let mut opt: Vec<Option<Vec<u8>>> = shards.into_iter().map(Some).collect();
        opt[0] = None;
        opt[1] = None;
        opt[2] = None;
        assert!(matches!(
            rs.reconstruct(&mut opt),
            Err(Error::TooFewShards { .. })
        ));
    }

    #[test]
    fn zero_parity_shards() {
        let rs = ReedSolomon::new(3, 0).unwrap();
        let mut shards: Vec<Vec<u8>> = (0..3).map(|i| rand_shard(i + 1, 8)).collect();
        rs.encode(&mut shards).unwrap();
        assert!(rs.verify(&shards).unwrap());
    }

    #[test]
    fn wrong_shard_count_rejected() {
        let rs = ReedSolomon::new(3, 2).unwrap();
        let mut shards: Vec<Vec<u8>> = (0..4).map(|_| vec![0u8; 8]).collect();
        assert!(matches!(
            rs.encode(&mut shards),
            Err(Error::WrongShardCount {
                expected: 5,
                actual: 4
            })
        ));
    }

    #[test]
    fn shard_size_mismatch_rejected() {
        let rs = ReedSolomon::new(2, 1).unwrap();
        let mut shards: Vec<Vec<u8>> = vec![vec![0u8; 8], vec![0u8; 9], vec![0u8; 8]];
        assert!(matches!(
            rs.encode(&mut shards),
            Err(Error::ShardSizeMismatch)
        ));
    }

    #[test]
    fn invalid_shard_counts_rejected() {
        assert!(matches!(
            ReedSolomon::new(0, 1),
            Err(Error::InvalidShardCounts { .. })
        ));
        assert!(matches!(
            ReedSolomon::new(200, 100),
            Err(Error::InvalidShardCounts { .. })
        ));
    }
}
