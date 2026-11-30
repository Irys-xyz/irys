//! Times every CPU packing implementation on this machine and prints the ranking.
//! `cargo run --release -p irys-c --example cpu_packing_tune -- [threads] [iterations]`

use irys_c::entropy_batch::tune;

fn main() {
    let mut args = std::env::args().skip(1);
    let threads: usize = args.next().map_or_else(
        || std::thread::available_parallelism().map_or(1, std::num::NonZero::get),
        |a| a.parse().expect("threads"),
    );
    let iterations: u32 = args
        .next()
        .map_or(1_000_000, |a| a.parse().expect("iterations"));
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .build()
        .expect("thread pool");
    let selection = tune::select(&pool, iterations);
    println!(
        "{} threads, {} iterations, tuned in {:.1} s",
        selection.threads,
        selection.target_iterations,
        selection.elapsed.as_secs_f64()
    );
    for c in &selection.candidates {
        println!(
            "  {:<12} {:>9.1} chunks/s",
            c.kind.name(),
            c.predicted_chunks_per_s
        );
    }
    println!("-> {}", selection.best);
}
