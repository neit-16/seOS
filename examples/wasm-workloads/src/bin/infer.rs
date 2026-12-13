//! `infer <model.onnx> <runs>`: MNIST's ONNX model (onnx/models, mnist-12) on `runs` made-up
//! 28x28 pictures, with tract; prints each tenth one's class and scores, and a tally.
use seos_workloads::{Rng, arg};
use tract_onnx::prelude::*;

const USAGE: &str = "infer <model.onnx> <runs>";

fn main() -> TractResult<()> {
    let args: Vec<String> = std::env::args().collect();
    let runs: usize = arg(&args, 2, USAGE).parse().expect("runs");
    let model = tract_onnx::onnx()
        .model_for_path(arg(&args, 1, USAGE))?
        .with_input_fact(0, f32::fact([1, 1, 28, 28]).into())?
        .into_optimized()?
        .into_runnable()?;
    let mut rng = Rng::new(7);
    let mut tally = [0usize; 10];
    for i in 0..runs {
        // A blurry stroke: random points along a line, spread over their neighbours.
        let mut px = vec![0f32; 28 * 28];
        let (x0, y0) = ((rng.next() % 20 + 4) as i32, (rng.next() % 20 + 4) as i32);
        let (dx, dy) = ((rng.next() % 5) as i32 - 2, (rng.next() % 5) as i32 - 2);
        for t in 0..12 {
            let (x, y) = (x0 + dx * t / 2, y0 + dy * t / 2);
            for (ox, oy) in [(0, 0), (1, 0), (0, 1), (-1, 0), (0, -1)] {
                let (x, y) = (x + ox, y + oy);
                if (0..28).contains(&x) && (0..28).contains(&y) {
                    px[(y * 28 + x) as usize] = 255.0;
                }
            }
        }
        let input = tract_ndarray::Array4::from_shape_vec((1, 1, 28, 28), px)?;
        let out = model.run(tvec!(Tensor::from(input).into()))?;
        let scores = out[0].to_array_view::<f32>()?;
        let (class, _) = scores
            .iter()
            .enumerate()
            .fold((0, f32::MIN), |b, (k, &s)| if s > b.1 { (k, s) } else { b });
        tally[class] += 1;
        if i % 10 == 0 {
            let s: Vec<String> = scores.iter().map(|v| format!("{v:.4}")).collect();
            println!("infer: run {i}: class {class}, scores {}", s.join(" "));
        }
    }
    println!("infer: {runs} runs, classes {tally:?}");
    Ok(())
}
