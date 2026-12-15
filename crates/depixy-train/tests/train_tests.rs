use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use burn::backend::{Autodiff, Flex, flex::FlexDevice};
use depixy_data::{DataLoaderConfig, build_fixed_synthetic_val_batch};
use depixy_model::{DepixyLossConfig, DepixyModelConfig};
use depixy_train::{
    TrainConfig, ValidateConfig, assert_loss_decreased, check_temporal_consistency,
    checkpoint_paths, compute_lr, list_complete_checkpoints, load_model_for_validation,
    run_training, run_validation,
};

type CpuAutodiff = Autodiff<Flex>;

fn temp_test_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "depixy_train_test_{name}_{}_{}",
        std::process::id(),
        nanos
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn find_tfevents_files(dir: &Path) -> Vec<PathBuf> {
    fs::read_dir(dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("events.out.tfevents."))
        })
        .collect()
}

#[test]
fn lr_schedule_covers_warmup_infinite_bounded_and_cyclic() {
    let mut cfg = TrainConfig {
        lr: 1e-3,
        warmup_steps: 10,
        max_steps: None,
        lr_cycle_steps: None,
        ..TrainConfig::default()
    };

    // Warmup ramp
    assert!((compute_lr(1, &cfg) - 1e-4).abs() < 1e-9);
    assert!((compute_lr(5, &cfg) - 5e-4).abs() < 1e-9);
    assert!((compute_lr(10, &cfg) - 1e-3).abs() < 1e-9);

    // Infinite mode stays constant after warmup
    assert!((compute_lr(500, &cfg) - 1e-3).abs() < 1e-9);

    // Bounded cosine decay ends at 0.05 * lr
    cfg.max_steps = Some(110);
    let mid_lr = compute_lr(60, &cfg);
    let end_lr = compute_lr(110, &cfg);
    assert!((mid_lr - 0.525e-3).abs() < 1e-7, "mid_lr={mid_lr}");
    assert!((end_lr - 0.05e-3).abs() < 1e-7, "end_lr={end_lr}");

    // Cyclic cosine mode repeats
    cfg.max_steps = None;
    cfg.lr_cycle_steps = Some(20);
    assert!((compute_lr(10, &cfg) - 1e-3).abs() < 1e-9);
    assert!((compute_lr(30, &cfg) - 1e-3).abs() < 1e-9);
    assert!(compute_lr(20, &cfg) < 1e-3);
}

#[test]
fn missing_explicit_data_dir_fails_hard_without_synthetic_fallback() {
    let root = temp_test_dir("missing_data");
    let cfg = TrainConfig {
        data_dir: Some(root.join("does_not_exist")),
        checkpoint_dir: root.join("ckpt"),
        tb_dir: root.join("tb"),
        max_steps: Some(2),
        image_size: 64,
        use_synthetic_for_test: false,
        ..TrainConfig::default()
    };

    let device = FlexDevice;
    let err = run_training::<CpuAutodiff>(&cfg, &device)
        .expect_err("missing dataset must return Err and never fall back to synthetic");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("does_not_exist") || msg.contains("dataset"),
        "unexpected error message: {msg}"
    );

    let val_cfg = ValidateConfig {
        data_dir: Some(root.join("does_not_exist")),
        checkpoint_dir: root.join("ckpt"),
        ..ValidateConfig::default()
    };
    assert!(run_validation::<Flex>(&val_cfg, &device).is_err());

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn cpu_bounded_training_checkpoint_resume_temporal_and_tensorboard() {
    let root = temp_test_dir("cpu_resume");
    let ckpt_dir = root.join("checkpoints");
    let tb_dir = root.join("tb");

    let model_cfg = DepixyModelConfig::new().with_base_channels(16);
    let base_cfg = TrainConfig {
        data_dir: None,
        cache_dir: None,
        amp_f16: false,
        checkpoint_dir: ckpt_dir.clone(),
        tb_dir: tb_dir.clone(),
        resume: None,
        max_steps: Some(16),
        batch_size: 2,
        seq_len: 3,
        image_size: 64,
        lr: 8e-4,
        warmup_steps: 2,
        lr_cycle_steps: None,
        log_every: 4,
        val_every: 8,
        checkpoint_every: 8,
        tb_image_every: 8,
        keep_last_checkpoints: 2,
        seed: 77,
        grad_accum_steps: 1,
        val_batches: 1,
        target_psnr_gain: None,
        model_config: model_cfg.clone(),
        loss_config: DepixyLossConfig::default(),
        use_synthetic_for_test: true,
        num_workers: 1,
        run_id: "cpu-test".to_string(),
    };

    let device = FlexDevice;
    let run1 = run_training::<CpuAutodiff>(&base_cfg, &device).expect("phase 1 training");
    assert_eq!(run1.start_step, 1);
    assert_eq!(run1.end_step, 16);
    assert_eq!(run1.last_checkpoint_step, Some(16));
    assert_eq!(run1.step_losses.len(), 16);

    // Check loss decreased during initial run
    let (init_l, fin_l) = assert_loss_decreased(&run1.step_losses).expect("loss should decrease");
    assert!(fin_l < init_l);

    // Verify atomic checkpoint files exist for step 16 and pruning kept <= 2
    let steps = list_complete_checkpoints(&ckpt_dir).unwrap();
    assert!(steps.contains(&16));
    assert!(steps.len() <= 2);
    let paths16 = checkpoint_paths(&ckpt_dir, 16);
    assert!(paths16.model_path.is_file());
    assert!(paths16.optimizer_path.is_file());
    assert!(paths16.meta_path.is_file());

    // Resume from step 16 and continue to step 24
    let resume_cfg = TrainConfig {
        resume: Some("latest".to_string()),
        max_steps: Some(24),
        checkpoint_every: 4,
        val_every: 4,
        tb_image_every: 4,
        ..base_cfg.clone()
    };
    let run2 = run_training::<CpuAutodiff>(&resume_cfg, &device).expect("phase 2 resumed training");
    assert_eq!(run2.start_step, 17);
    assert_eq!(run2.end_step, 24);
    assert_eq!(run2.step_losses.first().unwrap().0, 17);
    assert_eq!(run2.step_losses.last().unwrap().0, 24);
    assert_eq!(run2.last_checkpoint_step, Some(24));

    // Continuous loss progression: resumed end mean < initial phase 1 start mean
    let resumed_end_mean: f64 = run2.step_losses[run2.step_losses.len() - 4..]
        .iter()
        .map(|(_, l)| *l)
        .sum::<f64>()
        / 4.0;
    assert!(
        resumed_end_mean < init_l,
        "resumed end loss ({resumed_end_mean:.4}) should stay below initial loss ({init_l:.4})"
    );

    // Verify pruning kept only the 2 latest checkpoints (20 and 24)
    let steps_after = list_complete_checkpoints(&ckpt_dir).unwrap();
    assert_eq!(steps_after, vec![20, 24]);

    // Verify validation_summary.json was written
    assert!(ckpt_dir.join("validation_summary.json").is_file());

    // Verify TensorBoard event files exist and contain PNG image payloads
    let tf_files = find_tfevents_files(&tb_dir);
    assert!(
        !tf_files.is_empty(),
        "expected TensorBoard .tfevents file(s)"
    );
    let any_has_png = tf_files.iter().any(|p| {
        let bytes = fs::read(p).unwrap();
        bytes.windows(8).any(|w| w == b"\x89PNG\r\n\x1a\n")
    });
    assert!(
        any_has_png,
        "expected embedded PNG comparison image inside .tfevents"
    );

    // Verify validate flow & temporal consistency check on restored model
    let val_cfg = ValidateConfig {
        data_dir: None,
        cache_dir: None,
        amp_f16: false,
        checkpoint_dir: ckpt_dir.clone(),
        checkpoint: "latest".to_string(),
        tb_dir: Some(root.join("tb_val")),
        num_batches: 2,
        batch_size: 2,
        seq_len: 3,
        image_size: 64,
        seed: 99,
        loss_config: DepixyLossConfig::default(),
        use_synthetic_for_test: true,
    };
    let val_summary = run_validation::<Flex>(&val_cfg, &device).expect("validation run");
    assert_eq!(val_summary.checkpoint_step, Some(24));
    assert!(val_summary.psnr_masked_pred.is_finite());
    assert!(val_summary.temporal_consistency_error < 0.08);

    // Direct temporal consistency check on multi-frame [B, T, 3, H, W] outputs
    let (loaded_model, meta) =
        load_model_for_validation::<Flex>(&ckpt_dir, depixy_train::ResumeTarget::Step(24), &device)
            .unwrap();
    assert_eq!(meta.step, 24);
    let mut dl_cfg = DataLoaderConfig {
        batch_size: 2,
        seq_len: 4,
        height: 64,
        width: 64,
        ..DataLoaderConfig::default()
    };
    dl_cfg.augment.target_width = 64;
    dl_cfg.augment.target_height = 64;
    let val_batch = build_fixed_synthetic_val_batch(&dl_cfg, 1234).unwrap();
    let t_metrics = check_temporal_consistency(&loaded_model, &val_batch, &device);
    assert!(
        t_metrics.temporal_consistency_error < 0.08,
        "temporal_consistency_error={} >= 0.08",
        t_metrics.temporal_consistency_error
    );
    assert!(t_metrics.temporal_flicker_ratio.is_finite());

    let _ = fs::remove_dir_all(&root);
}

#[cfg(feature = "cuda")]
#[test]
fn cuda_training_checkpoint_resume_temporal_and_metrics() {
    use burn::backend::{Cuda, cuda::CudaDevice};

    type CudaAutodiff = Autodiff<Cuda>;

    let root = temp_test_dir("cuda_e2e");
    let ckpt_dir = root.join("checkpoints");
    let tb_dir = root.join("tb");
    let device = CudaDevice::default();

    let model_cfg = DepixyModelConfig::new().with_base_channels(16);
    let cfg1 = TrainConfig {
        data_dir: None,
        cache_dir: None,
        amp_f16: true,
        checkpoint_dir: ckpt_dir.clone(),
        tb_dir: tb_dir.clone(),
        resume: None,
        max_steps: Some(45),
        batch_size: 2,
        seq_len: 4,
        image_size: 64,
        lr: 3e-4,
        warmup_steps: 4,
        lr_cycle_steps: None,
        log_every: 9,
        val_every: 45,
        checkpoint_every: 45,
        tb_image_every: 45,
        keep_last_checkpoints: 3,
        seed: 42,
        grad_accum_steps: 1,
        val_batches: 1,
        target_psnr_gain: None,
        model_config: model_cfg.clone(),
        loss_config: DepixyLossConfig::default(),
        use_synthetic_for_test: true,
        num_workers: 2,
        run_id: "cuda-test".to_string(),
    };

    let run1 = run_training::<CudaAutodiff>(&cfg1, &device).expect("CUDA phase 1 training");
    assert_eq!(run1.end_step, 45);
    let (init1, fin1) = assert_loss_decreased(&run1.step_losses).expect("CUDA loss should drop");
    assert!(fin1 < init1);

    // Resume from step 45 -> 90
    let cfg2 = TrainConfig {
        resume: Some("45".to_string()),
        max_steps: Some(90),
        val_every: 45,
        checkpoint_every: 45,
        tb_image_every: 45,
        ..cfg1
    };
    let run2 = run_training::<CudaAutodiff>(&cfg2, &device).expect("CUDA phase 2 resumed training");
    assert_eq!(run2.start_step, 46);
    assert_eq!(run2.end_step, 90);
    assert_eq!(run2.step_losses.first().unwrap().0, 46);
    assert_eq!(run2.step_losses.last().unwrap().0, 90);

    let val = run2
        .final_validation
        .expect("final validation summary must be present");
    assert!(
        val.psnr_masked_pred > val.psnr_masked_input,
        "CUDA masked pred PSNR ({:.2}) must exceed input PSNR ({:.2})",
        val.psnr_masked_pred,
        val.psnr_masked_input
    );
    assert!(
        val.l1_masked_pred < val.l1_masked_input,
        "CUDA masked pred L1 ({:.4}) must be < input L1 ({:.4})",
        val.l1_masked_pred,
        val.l1_masked_input
    );
    assert!(
        val.psnr_unmasked_pred >= 30.0,
        "CUDA unmasked PSNR ({:.2} dB) must be >= 30.0 dB",
        val.psnr_unmasked_pred
    );
    assert!(
        val.temporal_consistency_error < 0.08,
        "CUDA temporal_consistency_error ({:.4}) must be < 0.08",
        val.temporal_consistency_error
    );

    let tf_files = find_tfevents_files(&tb_dir);
    assert!(!tf_files.is_empty());
    let has_png = tf_files.iter().any(|p| {
        fs::read(p)
            .unwrap()
            .windows(8)
            .any(|w| w == b"\x89PNG\r\n\x1a\n")
    });
    assert!(has_png);

    let _ = fs::remove_dir_all(&root);
}
