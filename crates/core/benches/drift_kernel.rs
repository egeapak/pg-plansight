//! Scalar-vs-SIMD criterion benchmarks for the online multivariate drift detector.

use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use pg_plansight_core::ml::{
    D_ACTIVE, D_PAD, DriftConfig, DriftModel, FeatureVector, SERIALIZED_LEN, step_scalar, step_simd,
};
use std::hint::black_box;
use std::time::Duration;

fn sample_feature_vector(i: u32) -> FeatureVector {
    let mut fv = FeatureVector {
        values: [0.0; D_PAD],
        mask: [0.0; D_PAD],
        topology_hash: 0x1234_5678,
    };
    let phase = (i as f32) * 0.01;
    for lane in 0..D_ACTIVE {
        fv.values[lane] = (phase + lane as f32 * 0.3).sin() + 1.5;
        fv.mask[lane] = 1.0;
    }
    fv
}

fn bench_drift_kernel(c: &mut Criterion) {
    let cfg = DriftConfig::default();

    let mut group = c.benchmark_group("drift_step_single");
    group.throughput(Throughput::Elements(1));

    group.bench_function("scalar", |b| {
        let mut model = DriftModel::new(7);
        let fv = sample_feature_vector(1);
        for _ in 0..40 {
            step_scalar(&mut model, &fv, &cfg);
        }
        let mut tick = 40u32;
        b.iter(|| {
            tick = tick.wrapping_add(1);
            let mut v = fv;
            v.values[0] = 1.5 + ((tick & 15) as f32) * 0.01;
            black_box(step_scalar(&mut model, black_box(&v), &cfg))
        });
    });

    group.bench_function("simd", |b| {
        let mut model = DriftModel::new(7);
        let fv = sample_feature_vector(1);
        for _ in 0..40 {
            step_simd(&mut model, &fv, &cfg);
        }
        let mut tick = 40u32;
        b.iter(|| {
            tick = tick.wrapping_add(1);
            let mut v = fv;
            v.values[0] = 1.5 + ((tick & 15) as f32) * 0.01;
            black_box(step_simd(&mut model, black_box(&v), &cfg))
        });
    });
    group.finish();

    let mut batch = c.benchmark_group("drift_batch_1000_queries");
    batch.throughput(Throughput::Elements(1000));

    batch.bench_function("scalar", |b| {
        let mut models: Vec<DriftModel> = (0..1000).map(|i| DriftModel::new(i as u64)).collect();
        let fvs: Vec<FeatureVector> = (0..1000).map(sample_feature_vector).collect();
        b.iter(|| {
            let mut sum = 0.0_f32;
            for (m, fv) in models.iter_mut().zip(fvs.iter()) {
                sum += step_scalar(m, fv, &cfg).score;
            }
            black_box(sum)
        });
    });

    batch.bench_function("simd", |b| {
        let mut models: Vec<DriftModel> = (0..1000).map(|i| DriftModel::new(i as u64)).collect();
        let fvs: Vec<FeatureVector> = (0..1000).map(sample_feature_vector).collect();
        b.iter(|| {
            let mut sum = 0.0_f32;
            for (m, fv) in models.iter_mut().zip(fvs.iter()) {
                sum += step_simd(m, fv, &cfg).score;
            }
            black_box(sum)
        });
    });
    batch.finish();

    let mut codec_grp = c.benchmark_group("drift_codec");
    codec_grp.throughput(Throughput::Bytes(SERIALIZED_LEN as u64));
    let model = DriftModel::new(42);
    let mut encoded = [0u8; SERIALIZED_LEN];
    model.encode(&mut encoded);

    codec_grp.bench_function("encode", |b| {
        let mut out = [0u8; SERIALIZED_LEN];
        b.iter(|| {
            model.encode(black_box(&mut out));
            black_box(&out);
        });
    });
    codec_grp.bench_function("decode", |b| {
        b.iter(|| black_box(DriftModel::decode(black_box(&encoded)).unwrap()));
    });
    codec_grp.finish();
}

criterion_group! {
    name = benches;
    config = Criterion::default()
        .warm_up_time(Duration::from_secs(1))
        .measurement_time(Duration::from_secs(2));
    targets = bench_drift_kernel
}
criterion_main!(benches);
