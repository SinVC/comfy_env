use super::tx::AttemptOutcome;
use crate::cli::{
    TxAbortArgs, UpdateInspectArgs, UpdatePromoteArgs, UpdateResolveArgs, UpdateRunArgs,
};
use crate::dependency_sync;
use crate::domain::{
    AppError, AppResult, GroupName, ProjectRoot, TORCH_FAMILY, TxId, TxKind, TxStatus,
};
use crate::platform;
use crate::state_ledger::{self, OpKind, OperationLink, TransactionRecord};
use crate::toml_support;

pub fn cmd_update_run(args: UpdateRunArgs, root: &ProjectRoot) -> AppResult<()> {
    let (config, uv) = super::configured_uv(root)?;
    let comfy = super::runtime::configured_entry(root, &config)?;
    let torch = toml_support::read_dependency_group(&root.pyproject_toml(), "torch")?;
    if !TORCH_FAMILY.iter().all(|name| {
        torch
            .iter()
            .any(|spec| toml_support::normalize_package_name(spec) == *name)
    }) {
        return Err(AppError::usage(
            "torch group is not ready; run 'gov install torch' first",
        ));
    }
    let requirements = match args.requirements_file {
        Some(path) => path,
        None => comfy.join("requirements.txt"),
    };
    if !requirements.is_file() {
        return Err(AppError::usage(format!(
            "requirements file missing: {}",
            requirements.display()
        )));
    }
    let requirements = std::path::absolute(requirements)?;
    let contents = std::fs::read_to_string(&requirements)?;
    let specs = super::install::parse_core_requirements(&requirements, &contents)?;
    let source_hash = crate::fs_support::sha256_bytes(contents.as_bytes());

    let baseline = super::tx::truth_hashes(root.as_path())?;
    let stage = dependency_sync::create_staged_workdir(root)?;
    let id = state_ledger::next_tx_id()?;
    let candidate = root
        .as_path()
        .join(&config.runtime.candidate_root)
        .join(&id.0);
    let mut tx = TransactionRecord {
        id: id.0,
        kind: TxKind::CoreUpdate,
        status: Some(TxStatus::Running),
        subject: "core".into(),
        created_at: Some(state_ledger::now_string()?),
        candidate_env: platform::to_state_path(&candidate),
        staged_workdir: platform::to_state_path(stage.path()),

        observed_requirements: specs,

        source_requirements_path: Some(platform::to_state_path(&requirements)),
        source_requirements_sha256: Some(source_hash),
        ..Default::default()
    };
    super::tx::prepare_transaction(stage.path(), &GroupName("core".into()), &tx)?;
    super::tx::begin_observation(root, &mut tx, baseline)?;
    let stage_path = stage.persist();
    match super::tx::run_attempt(
        root,
        &config,
        &uv,
        &mut tx,
        &stage_path,
        args.timeout.unwrap_or(config.tx.timeout_seconds),
        TxStatus::Completed,
    )? {
        AttemptOutcome::NeedsResolution => println!("Update needs resolution: {}", tx.id),
        AttemptOutcome::Observed => println!("Update {}: {}", tx.id, tx.status.unwrap()),
    }
    Ok(())
}

pub fn cmd_update_inspect(args: UpdateInspectArgs, root: &ProjectRoot) -> AppResult<()> {
    let tx = state_ledger::load_transaction(root, &TxId(args.tx_id))?;
    ensure_core_update(&tx)?;
    super::tx::inspect_transaction(root, &tx)
}
pub fn cmd_update_abort(args: TxAbortArgs, root: &ProjectRoot) -> AppResult<()> {
    let mut tx = state_ledger::load_transaction(root, &TxId(args.tx_id))?;
    ensure_core_update(&tx)?;
    super::tx::abort(root, &mut tx, args.confirm_stopped)?;
    println!("Update aborted: {}", tx.id);
    Ok(())
}

pub fn cmd_update_resolve(args: UpdateResolveArgs, root: &ProjectRoot) -> AppResult<()> {
    let mut tx = state_ledger::load_transaction(root, &TxId(args.tx_id))?;
    ensure_core_update(&tx)?;
    if tx.status != Some(TxStatus::NeedsResolution) {
        return Err(AppError::usage("update is not awaiting resolution"));
    }
    let mut pins = args.pins;
    if let Some(path) = args.pins_file {
        pins.extend(super::pin::read_pins_file(&path)?);
    }
    super::pin::merge_resolution_pins(&mut tx, pins, args.override_requirements)?;
    let (config, uv) = super::configured_uv(root)?;
    super::runtime::configured_entry(root, &config)?;

    let stage = super::tx::restage_resolution(root, &GroupName("core".into()), &mut tx)?;
    let outcome = super::tx::run_attempt(
        root,
        &config,
        &uv,
        &mut tx,
        &stage,
        config.tx.timeout_seconds,
        TxStatus::Resolved,
    )?;
    if let AttemptOutcome::NeedsResolution = outcome {
        println!("Update still needs resolution: {}", tx.id);
        if !args.override_requirements {
            println!(
                "Use --override-requirements to explicitly override incompatible requirements."
            );
        }
        return Ok(());
    }
    println!("Update {}: {}", tx.id, tx.status.unwrap());
    Ok(())
}

pub fn cmd_update_promote(args: UpdatePromoteArgs, root: &ProjectRoot) -> AppResult<()> {
    let tx = state_ledger::load_transaction(root, &TxId(args.tx_id))?;
    ensure_core_update(&tx)?;
    if super::production::resume_link(root, OpKind::CorePromote, &tx.id)? {
        return Ok(());
    }
    crate::safety_guards::ensure_production_recoverable(root)?;
    let (config, uv) = super::configured_uv(root)?;
    let (stage, uv) = super::tx::check_snapshot(
        root,
        &config,
        &uv,
        &tx,
        args.allow_failed_run,
        args.approve_core,
    )?;
    if let (Some(path), Some(expected)) =
        (&tx.source_requirements_path, &tx.source_requirements_sha256)
    {
        let actual = crate::fs_support::sha256_if_exists(&platform::from_state_path(path))?;
        if actual.as_ref() != Some(expected) {
            return Err(AppError::usage(
                "core requirements changed after observation; run 'gov update run' again",
            ));
        }
    }
    let promotion = OperationLink::Promotion {
        tx_id: TxId(tx.id.clone()),
        reason: args.reason,
        keep_artifacts: args.keep_artifacts,
    };
    super::production::commit(
        root,
        OpKind::CorePromote,
        &tx.id,
        Some(promotion),
        |_| Ok(()),
        |write| super::tx::apply_snapshot(root, &config, &uv, &tx, &stage, write),
    )?;
    super::prune_history(root, &config);
    println!("Update promoted: {}", tx.id);
    Ok(())
}

fn ensure_core_update(tx: &TransactionRecord) -> AppResult<()> {
    if tx.kind != TxKind::CoreUpdate {
        return Err(AppError::usage(format!(
            "transaction {} is not a core update",
            tx.id
        )));
    }
    Ok(())
}
