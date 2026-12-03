//! Word-addressed memory the core runs on.
//!
//! The core sees stable memory as a sequence of little-endian `u32` words. The canister supplies
//! an implementation over the raw Stable64 API; tests use [`VecMem`]. An implementation is
//! trusted to keep the contract below, and nothing else is assumed about it.

use vstd::prelude::*;

verus! {

/// Words in one 64 KiB stable-memory page.
pub const PAGE_WORDS: u64 = 16384;

/// Word-addressed memory: the contract the core assumes of stable memory.
pub trait Mem {
    /// The whole memory, one entry per 32-bit word.
    spec fn words(&self) -> Seq<u32>;

    /// Number of words in memory.
    fn word_len(&self) -> (r: u64)
        ensures
            r == self.words().len(),
    ;

    /// Reads word `w`.
    fn read(&self, w: u64) -> (r: u32)
        requires
            w < self.words().len(),
        ensures
            r == self.words()[w as int],
    ;

    /// Writes `v` to word `w`; every other word keeps its value.
    fn write(&mut self, w: u64, v: u32)
        requires
            w < old(self).words().len(),
        ensures
            final(self).words() == old(self).words().update(w as int, v),
    ;

    /// Reads `dst.len()` consecutive words into `dst`.
    fn read_words_into(&self, w: u64, dst: &mut [u32])
        requires
            w + old(dst)@.len() <= self.words().len(),
        ensures
            final(dst)@ == self.words().subrange(w as int, w + old(dst)@.len()),
    ;

    /// Writes `src` as consecutive words starting at `w`; every other word keeps its value.
    fn write_words(&mut self, w: u64, src: &[u32])
        requires
            w + src@.len() <= old(self).words().len(),
        ensures
            final(self).words() == old(self).words().subrange(0, w as int) + src@ + old(
                self,
            ).words().subrange(w + src@.len(), old(self).words().len() as int),
    ;

    /// Appends one 64 KiB page ([`PAGE_WORDS`] words), the unit the IC grows stable memory by. New
    /// words hold unspecified values; existing words keep theirs. A refusal (the subnet is out of
    /// memory) changes nothing.
    fn grow_page(&mut self) -> (ok: bool)
        ensures
            ok ==> final(self).words().len() == old(self).words().len() + PAGE_WORDS,
            ok ==> final(self).words().subrange(0, old(self).words().len() as int) == old(self).words(),
            !ok ==> final(self).words() == old(self).words(),
    ;
}

/// Heap memory for tests and benches.
pub struct VecMem {
    /// The memory, one entry per word.
    pub words: Vec<u32>,
}

impl VecMem {
    /// Creates an empty memory.
    #[must_use]
    pub fn new() -> (r: Self)
        ensures
            r.words@.len() == 0,
    {
        VecMem { words: Vec::new() }
    }
}

impl Mem for VecMem {
    open spec fn words(&self) -> Seq<u32> {
        self.words@
    }

    fn word_len(&self) -> (r: u64) {
        self.words.len() as u64
    }

    fn read(&self, w: u64) -> (r: u32) {
        #[expect(unused_variables, reason = "Read only by the proof, which the plain build erases.")]
        let words_len = self.words.len();
        proof {
            assert(w < words_len);
        }
        self.words[w as usize]
    }

    fn write(&mut self, w: u64, v: u32) {
        #[expect(unused_variables, reason = "Read only by the proof, which the plain build erases.")]
        let words_len = self.words.len();
        proof {
            assert(w < words_len);
        }
        self.words.set(w as usize, v);
    }

    fn read_words_into(&self, w: u64, dst: &mut [u32]) {
        #[expect(unused_variables, reason = "Read only by the proof, which the plain build erases.")]
        let len = self.words.len();
        let n = dst.len();
        let mut j: usize = 0;
        while j < n
            invariant
                j <= n,
                n == dst@.len(),
                len == self.words@.len(),
                w + n <= len,
                forall|t: int| 0 <= t < j ==> #[trigger] dst@[t] == self.words@[w + t],
            decreases n - j,
        {
            let at = (w + j as u64) as usize;
            dst[j] = self.words[at];
            j += 1;
        }
        proof {
            assert(dst@ =~= self.words@.subrange(w as int, w + n));
        }
    }

    fn write_words(&mut self, w: u64, src: &[u32]) {
        let ghost before = self.words@;
        #[expect(unused_variables, reason = "Read only by the proof, which the plain build erases.")]
        let len = self.words.len();
        let n = src.len();
        let mut j: usize = 0;
        while j < n
            invariant
                j <= n,
                n == src@.len(),
                len == before.len(),
                w + n <= before.len(),
                self.words@.len() == before.len(),
                forall|x: int|
                    0 <= x < before.len() ==> #[trigger] self.words@[x] == if w <= x < w + j {
                        src@[x - w]
                    } else {
                        before[x]
                    },
            decreases n - j,
        {
            let at = (w + j as u64) as usize;
            self.words.set(at, src[j]);
            j += 1;
        }
        proof {
            assert(self.words@ =~= before.subrange(0, w as int) + src@ + before.subrange(
                w + n,
                before.len() as int,
            ));
        }
    }

    fn grow_page(&mut self) -> (ok: bool) {
        let n = PAGE_WORDS;
        if self.words.len() > usize::MAX - n as usize {
            return false;
        }
        let ghost before = self.words@;
        let mut i: u64 = 0;
        while i < n
            invariant
                i <= n,
                self.words@.len() == before.len() + i,
                self.words@.subrange(0, before.len() as int) == before,
                before.len() + n <= usize::MAX,
            decreases n - i,
        {
            self.words.push(0);
            assert(self.words@.subrange(0, before.len() as int) =~= before);
            i += 1;
        }
        true
    }
}

} // verus!

impl Default for VecMem {
    fn default() -> Self {
        Self::new()
    }
}
