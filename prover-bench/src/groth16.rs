//! Groth16 over BN254 (arkworks), proving a chain of squarings.

use ark_bn254::{Bn254, Fr};
use ark_ff::Field;
use ark_groth16::Groth16;
use ark_relations::gr1cs::{ConstraintSynthesizer, ConstraintSystemRef, SynthesisError};
use ark_relations::lc;
use ark_snark::SNARK;
use ark_std::rand::{rngs::StdRng, SeedableRng};

const START: u64 = 3;

#[derive(Clone, Copy)]
struct Squarings(usize);

impl ConstraintSynthesizer<Fr> for Squarings {
    fn generate_constraints(self, cs: ConstraintSystemRef<Fr>) -> Result<(), SynthesisError> {
        let mut value = Fr::from(START);
        let mut x = cs.new_witness_variable(|| Ok(value))?;
        for i in 1..=self.0 {
            value.square_in_place();
            let y = if i == self.0 {
                cs.new_input_variable(|| Ok(value))?
            } else {
                cs.new_witness_variable(|| Ok(value))?
            };
            cs.enforce_r1cs_constraint(|| lc!() + x, || lc!() + x, || lc!() + y)?;
            x = y;
        }
        Ok(())
    }
}

pub fn run(log_constraints: usize, rounds: usize) {
    // Slightly under the power of two, so the FFT domain does not double.
    let circuit = Squarings((1 << log_constraints) - 8);
    let mut rng = StdRng::seed_from_u64(1);
    let (pk, vk) = Groth16::<Bn254>::circuit_specific_setup(circuit, &mut rng).unwrap();

    let mut last = None;
    crate::measure("groth16", rounds, || {
        last = Some(Groth16::<Bn254>::prove(&pk, circuit, &mut rng).expect("proving failed"));
    });

    let mut output = Fr::from(START);
    for _ in 0..circuit.0 {
        output.square_in_place();
    }
    assert!(Groth16::<Bn254>::verify(&vk, &[output], &last.unwrap()).unwrap());
}
