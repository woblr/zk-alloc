//! A Plonky3 STARK over BabyBear with Poseidon2 Merkle trees: 96 columns, 32
//! multiplication constraints per row, blowup 2.

use p3_air::{Air, AirBuilder, BaseAir, WindowAccess};
use p3_baby_bear::{BabyBear, Poseidon2BabyBear};
use p3_challenger::DuplexChallenger;
use p3_commit::ExtensionMmcs;
use p3_dft::Radix2DitParallel;
use p3_field::extension::BinomialExtensionField;
use p3_field::{Field, PrimeCharacteristicRing};
use p3_fri::{FriParameters, TwoAdicFriPcs};
use p3_matrix::dense::RowMajorMatrix;
use p3_merkle_tree::MerkleTreeMmcs;
use p3_symmetric::{PaddingFreeSponge, TruncatedPermutation};
use p3_uni_stark::{prove, verify, StarkConfig};
use rand::rngs::SmallRng;
use rand::SeedableRng;

const MULS: usize = 32;
const WIDTH: usize = MULS * 3;

/// Every row holds triples `(x, y, x² · y)`.
struct MulAir;

impl<F> BaseAir<F> for MulAir {
    fn width(&self) -> usize {
        WIDTH
    }
}

impl<AB: AirBuilder> Air<AB> for MulAir {
    fn eval(&self, builder: &mut AB) {
        let main = builder.main();
        let row = main.current_slice();
        for i in 0..MULS {
            let (x, y, z) = (row[3 * i], row[3 * i + 1], row[3 * i + 2]);
            builder.assert_zero(x * x * y - z);
        }
    }
}

type Val = BabyBear;
type Perm = Poseidon2BabyBear<16>;
type Hash = PaddingFreeSponge<Perm, 16, 8, 8>;
type Compress = TruncatedPermutation<Perm, 2, 8, 16>;
type Packed = <Val as Field>::Packing;
type ValMmcs = MerkleTreeMmcs<Packed, Packed, Hash, Compress, 2, 8>;
type Challenge = BinomialExtensionField<Val, 4>;
type ChallengeMmcs = ExtensionMmcs<Val, Challenge, ValMmcs>;
type Challenger = DuplexChallenger<Val, Perm, 16, 8>;
type Dft = Radix2DitParallel<Val>;
type Pcs = TwoAdicFriPcs<Val, Dft, ValMmcs, ChallengeMmcs>;
type Config = StarkConfig<Pcs, Challenge, Challenger>;

fn config() -> Config {
    let perm = Perm::new_from_rng_128(&mut SmallRng::seed_from_u64(1));
    let mmcs = ValMmcs::new(Hash::new(perm.clone()), Compress::new(perm.clone()), 0);
    let fri = FriParameters {
        log_blowup: 1,
        log_final_poly_len: 0,
        max_log_arity: 1,
        num_queries: 100,
        batch_proof_of_work_bits: 0,
        commit_proof_of_work_bits: 0,
        query_proof_of_work_bits: 8,
        mmcs: ChallengeMmcs::new(mmcs.clone()),
    };
    Config::new(Pcs::new(Dft::default(), mmcs, fri), Challenger::new(perm))
}

fn trace(log_rows: usize) -> RowMajorMatrix<Val> {
    let mut values = Val::zero_vec(WIDTH << log_rows);
    for (i, cell) in values.chunks_exact_mut(3).enumerate() {
        let i = i as u32;
        cell[0] = Val::from_u32(i & 0xff_ffff);
        cell[1] = Val::from_u32(i.wrapping_mul(2_654_435_761) >> 5);
        cell[2] = cell[0] * cell[0] * cell[1];
    }
    RowMajorMatrix::new(values, WIDTH)
}

pub fn run(log_rows: usize, rounds: usize) {
    let config = config();
    let mut last = None;
    crate::measure("plonky3", rounds, || {
        last = None;
        last = Some(prove(&config, &MulAir, trace(log_rows), &[]).expect("proving failed"));
    });
    verify(&config, &MulAir, &last.unwrap(), &[]).expect("invalid proof");
}
