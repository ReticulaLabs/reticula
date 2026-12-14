//! Emit a stamp for a fixed message hash, for cross-checking against the
//! reference implementation (see tools/check-stamp-interop.py).

use reticula_lxmf::stamper::StampWork;

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let message_id: [u8; 32] = core::array::from_fn(|i| i as u8);
    let cost: u8 = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(8);

    let mut rng = rand_core::UnwrapErr(getrandom::SysRng);
    let work = StampWork::new(&message_id).await;
    let stamp = work
        .generate(cost, &mut rng, 0, |_| false)
        .await
        .expect("stamp found");

    println!("message_id={}", hex(&message_id));
    println!("cost={cost}");
    println!("stamp={}", hex(stamp.bytes()));
    println!("value={}", stamp.value);
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}