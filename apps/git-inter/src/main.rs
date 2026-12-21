mod args;

use std::io::Write;
use std::process::ExitCode;

use args::{Cli, Command, default_lock_path};
use clap::Parser;
use git_inter_core::edit::{
	self, AddArtifactSourceRequest, ArtifactRequest, ArtifactSourcesRequest, SourceRequest,
};
use git_inter_core::error::{Error, Result};
use git_inter_core::inspect::{self, InspectOptions};
use git_inter_core::sync::{self, SyncOptions};
use git_inter_core::tree::{self, TreeOptions};
use git_inter_core::workspace::resolve_path;

fn init_logger(verbose: bool) {
	let level = if verbose {
		log::LevelFilter::Debug
	} else {
		log::LevelFilter::Info
	};
	let mut builder = env_logger::Builder::new();
	builder.filter_level(level).format(|buf, record| {
		if record.level() == log::Level::Info {
			writeln!(buf, "{}", record.args())
		} else {
			writeln!(
				buf,
				"{}: {}",
				record.level().as_str().to_lowercase(),
				record.args()
			)
		}
	});
	if builder.try_init().is_err() {
		// A logger installed earlier by the host process stays in charge.
	}
}

fn execute(cli: Cli) -> Result<()> {
	let config_path = resolve_path(&cli.config)?;
	let lock_path = match &cli.lock {
		Some(path) => resolve_path(path)?,
		None => default_lock_path(&config_path),
	};
	match cli.command {
		Command::Sync(args) => sync::run(&SyncOptions {
			config_path: config_path.clone(),
			lock_path,
			sources: args.sources,
			locked: args.locked,
			dry_run: args.dry_run,
			on_conflict: args.on_conflict.map(Into::into),
			backend: args.backend.map(Into::into),
			cache_dir: args.cache_dir,
		})
		.map(drop),
		Command::Tree(args) => {
			let report = tree::inspect(&TreeOptions {
				config_path,
				lock_path,
				source: args.source_name,
				locked: args.locked,
				cache_dir: args.cache_dir,
			})?;
			if args.json {
				return tree::write_json(&report, std::io::stdout().lock());
			}
			// The commit is a note for people; the entries are the output that can be piped.
			log::info!("{}: {}", report.source, report.commit);
			tree::write_text(&report, std::io::stdout().lock())
		}
		Command::Inspect(args) => {
			let report = inspect::inspect(&InspectOptions {
				config_path,
				lock_path,
				source: args.source_name,
				source_path: args.source_path,
				target_path: args.target_path,
				cache_dir: args.cache_dir,
			})?;
			if args.json {
				inspect::write_json(&report, std::io::stdout().lock())
			} else {
				inspect::write_text(&report, std::io::stdout().lock())
			}
		}
		Command::Source(args) => {
			if args.remove {
				let outcome = edit::remove_source(&config_path, &lock_path, &args.name)?;
				log::info!(
					"removed source '{}' and {} artifact(s)",
					args.name,
					outcome.artifacts_removed
				);
				log::info!("files that were already synchronized stay in the project");
				return Ok(());
			}
			let repository = args
				.repository
				.as_deref()
				.ok_or_else(|| Error::Config("a repository is required when adding a source".to_owned()))?;
			edit::add_source(
				&config_path,
				&lock_path,
				&SourceRequest {
					name: &args.name,
					repository,
					branch: args.branch.as_deref(),
					commit: args.commit.as_deref(),
				},
			)?;
			log::info!("added source '{}'", args.name);
			Ok(())
		}
		Command::Artifact(args) => {
			if args.remove {
				let source_path = required_artifact_path(args.source_path, "source")?;
				let target_path = required_artifact_path(args.target_path, "target")?;
				edit::remove_artifact(
					&config_path,
					&lock_path,
					&args.source_name,
					&source_path,
					&target_path,
				)?;
				log::info!(
					"removed artifact '{}' -> '{}' from source '{}'",
					source_path,
					target_path,
					args.source_name
				);
				log::info!("files that were already synchronized stay in the project");
				return Ok(());
			}
			if args.add_source {
				let source_path = required_artifact_path(args.source_path, "new source")?;
				let anchor_source_path = required_artifact_path(args.target_path, "anchor source")?;
				edit::add_artifact_source(
					&config_path,
					&lock_path,
					&AddArtifactSourceRequest {
						source_name: &args.source_name,
						source_path: &source_path,
						anchor_source_path: &anchor_source_path,
						anchor_target_path: args.anchor_target_path.as_deref(),
					},
				)?;
				log::info!(
					"added source path '{}' after '{}' in source '{}'",
					source_path,
					anchor_source_path,
					args.source_name
				);
				return Ok(());
			}
			let (source_paths, target_path) = match args.multiple {
				Some(mut paths) => {
					let target_path = paths
						.pop()
						.ok_or_else(|| Error::Config("a target path is required with -m".to_owned()))?;
					(paths, target_path)
				}
				None => {
					let source_path = required_artifact_path(args.source_path, "source")?;
					let target_path = required_artifact_path(args.target_path, "target")?;
					(vec![source_path], target_path)
				}
			};
			let source_paths: Vec<&str> = source_paths.iter().map(String::as_str).collect();
			if let [source_path] = source_paths.as_slice() {
				edit::add_artifact(
					&config_path,
					&lock_path,
					&ArtifactRequest {
						source_name: &args.source_name,
						source_path,
						target_path: &target_path,
						mixed: args.mixed,
					},
				)?;
			} else {
				edit::add_artifact_sources(
					&config_path,
					&lock_path,
					&ArtifactSourcesRequest {
						source_name: &args.source_name,
						source_paths: &source_paths,
						target_path: &target_path,
						mixed: args.mixed,
					},
				)?;
			}
			log::info!(
				"added {} source path(s) -> '{}' from source '{}'; run `git-inter sync` to fetch them",
				source_paths.len(),
				target_path,
				args.source_name
			);
			Ok(())
		}
	}
}

fn required_artifact_path(path: Option<String>, role: &str) -> Result<String> {
	path.ok_or_else(|| Error::Config(format!("a {role} path is required")))
}

fn main() -> ExitCode {
	let cli = Cli::parse();
	init_logger(cli.verbose);
	match execute(cli) {
		Ok(()) => ExitCode::SUCCESS,
		Err(error) => {
			log::error!("{error}");
			match error {
				Error::Rejected(_) => ExitCode::from(2),
				_ => ExitCode::FAILURE,
			}
		}
	}
}
