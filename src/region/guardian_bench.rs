//! 私有世界的可复现逐帧基准。普通测试和发布构建都不读取世界。
use crate::codec::{Frame, Options};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{env, fs, path::PathBuf, time::Instant};

#[test]
#[ignore = "需要 Guardian 实验的 3826 至 3838 快照"]
fn guardian_frame_roundtrips() -> Result<()> {
    let Some(root) = env::var_os("AV_GUARDIAN_WORLD") else {
        // CI 也执行 --include-ignored；只有显式提供存档时才运行这个本地基准。
        eprintln!("跳过私有存档基准，可通过 AV_GUARDIAN_WORLD 提供样本");
        return Ok(());
    };
    let root = PathBuf::from(root);
    let report: Value = serde_json::from_str(include_str!(
        "../../docs/benchmarks/guardian-chunk-save-20261204.json"
    ))?;
    let mut results = json!({});
    let cfg = Options {
        recipe_workers: 1,
        zstd_region_level: 16,
        ..Options::default()
    };
    for (group, reference) in [
        ("delta", "paired_delta"),
        ("initial_entity", "independent_entities"),
    ] {
        let mut rows = Vec::new();
        let mut manifest = Vec::new();
        for item in report["individual_frame_bytes"][group]["rows"]
            .as_array()
            .unwrap()
        {
            let revision = item[0].as_u64().unwrap();
            let path = item[1].as_str().unwrap();
            let raw = fs::read(root.join(revision.to_string()).join(path))?;
            let old = (group == "delta")
                .then(|| fs::read(root.join((revision - 1).to_string()).join(path)))
                .transpose()?;
            let parent_sha = old
                .as_ref()
                .map_or_else(|| "-".into(), |b| format!("{:x}", Sha256::digest(b)));
            manifest.push(format!(
                "{revision}\t{path}\t{parent_sha}\t{:x}\n",
                Sha256::digest(&raw)
            ));
            let prior = old.as_deref().map(|b| (*blake3::hash(b).as_bytes(), b));
            let start = Instant::now();
            let frame = Frame::region(&raw, cfg, prior)?;
            let enc_us = start.elapsed().as_micros() as u64;
            let bytes = frame.bytes.len();
            let tag = frame.tag;
            let start = Instant::now();
            let restored = if Frame::delta_tag(tag) {
                frame.apply_delta(old.as_deref().context("missing parent")?, raw.len())?
            } else {
                frame.decode(raw.len())?
            };
            let dec_us = start.elapsed().as_micros() as u64;
            ensure!(
                restored == raw,
                "{group} {revision}/{path} did not round trip"
            );
            rows.push(json!([revision, path, bytes, enc_us, dec_us]));
        }
        manifest.sort_unstable();
        let digest = format!("{:x}", Sha256::digest(manifest.concat().as_bytes()));
        ensure!(
            report[reference]["input_digest"] == digest,
            "{group} input manifest differs: {digest}"
        );
        eprintln!("{group}: {} verified frames", rows.len());
        results[group] = json!({"input_digest": digest, "columns": ["target", "path", "frame_bytes", "encode_us", "decode_us"], "rows": rows});
    }
    if let Some(output) = env::var_os("AV_GUARDIAN_RESULT") {
        fs::write(output, serde_json::to_vec(&results)?)?;
    }
    Ok(())
}
