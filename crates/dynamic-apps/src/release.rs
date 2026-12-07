//! `dynamicApps.release [appId, releaseId]`: one build of an app's source into
//! a package a VM can run. A built release never changes.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::future::Future;
use std::io::Read;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use rivetkit::{action, Action, Actor, ActorKeySegment, Ctx, Handles};
use rivetkit_client::{Client, GetOptions};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::error::user_error;
use crate::names::{APP_ACTOR, LOGS_ACTOR};
use crate::vms::{self, ClientVms, RunOutput, Vms};

pub(crate) const MAX_SOURCE_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const MAX_FILES: usize = 2_000;
pub(crate) const MAX_DEPENDENCIES: usize = 256;
pub(crate) const MAX_ARTIFACT_BYTES: usize = 64 * 1024 * 1024;
/// The longest one install, bundle or prune may run.
const STEP_TIMEOUT_MS: u64 = 5 * 60 * 1000;
/// The build VM destroys itself when the build stops renewing this.
const BUILD_LEASE_MS: u64 = 10 * 60 * 1000;
/// Room for the dependencies before the prune, npm's cache and the archive.
const BUILD_FILESYSTEM_BYTES: u64 = 512 * 1024 * 1024;
const BUILD_FILESYSTEM_FILES: u64 = 200_000;
/// Part of every release id, so a change to the build gives new ids.
const BUILDER_VERSION: &str = "dynamic-apps-builder-1";
const ESBUILD: &str = "esbuild-wasm@0.27.4";
/// In a VM, a RivetKit app that only calls `registry.start()` exits before its
/// node connects, because nothing there keeps Node running as it does outside
/// a VM. This timer at the top of the bundle does.
const KEEP_ALIVE_BANNER: &str = "--banner:js=setInterval(() => {}, 2147483647);";
const APP_DIR: &str = "/app";
const OUT_DIR: &str = "/tmp/dynamic-apps-out";
/// The package every release is, and so part of where a VM mounts it.
pub(crate) const PACKAGE_NAME: &str = "dynamic-app";
/// Where the bundled entry is inside the package.
pub(crate) const BUNDLE_PATH: &str = "dist/main.mjs";
const MANIFEST_PATH: &str = "agentos-package.json";
/// One action to a VM carries at most 767 KiB.
const WRITE_BATCH_BYTES: usize = 512 * 1024;
/// 384 KiB is 512 KiB as base64, which one `v1.process.run` answer holds.
const EXPORT_PART_BYTES: usize = 384 * 1024;
const TEMP_ARTIFACT_ACTOR: &str = "tempArtifact";
const TEMP_ARTIFACT_CHUNK_BYTES: usize = 512 * 1024;
const OUTPUT_TAIL_BYTES: usize = 2_000;
const LOG_BATCH_BYTES: usize = 256 * 1024;

/// Removes the native packages every RivetKit app pulls in and never loads in
/// a VM, then lists the native addons that are left.
const FIND_NATIVE_ADDONS: &str =
	"rm -rf node_modules/@rivetkit/rivetkit-napi-* node_modules/@rivetkit/engine-cli-* \
	&& find . -name '*.node' -type f | head -n 5";
/// Packs the app the same way every time and cuts the archive into parts.
/// `node_modules/.bin` holds links that point up a folder, which a VM refuses.
fn pack_script() -> String {
	format!(
		"if [ -d node_modules ]; then find node_modules -name .bin -type d -prune -exec rm -rf {{}} +; fi \
		&& rm -rf {OUT_DIR} && mkdir -p {OUT_DIR} \
		&& tar --sort=name --mtime=@0 --owner=0 --group=0 -czf - . | split -b {EXPORT_PART_BYTES} - {OUT_DIR}/part. \
		&& ls {OUT_DIR}"
	)
}

/// One source file as a client sends it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum FileContent {
	Text(String),
	Bytes(#[serde(with = "serde_bytes")] Vec<u8>),
	/// `["$Uint8Array", "<base64>"]`, the form bytes take in JSON.
	Tagged(String, String),
}

/// An app's source: file contents by path, relative to the app's root.
pub type SourceFiles = BTreeMap<String, FileContent>;

impl FileContent {
	/// The smallest form that survives JSON.
	pub(crate) fn from_bytes(bytes: &[u8]) -> Self {
		match std::str::from_utf8(bytes) {
			Ok(text) => Self::Text(text.to_owned()),
			Err(_) => Self::Tagged("$Uint8Array".to_owned(), STANDARD.encode(bytes)),
		}
	}

	fn into_bytes(self, path: &str) -> Result<Vec<u8>> {
		match self {
			Self::Text(text) => Ok(text.into_bytes()),
			Self::Bytes(bytes) => Ok(bytes),
			Self::Tagged(tag, data) if tag == "$Uint8Array" => STANDARD
				.decode(data)
				.map_err(|_| user_error("invalid_source", format!("{path} is not valid base64"))),
			Self::Tagged(..) => Err(user_error(
				"invalid_source",
				format!("{path} must be text or bytes"),
			)),
		}
	}
}

/// Checks every path and returns the files as bytes.
pub(crate) fn source_bytes(files: SourceFiles) -> Result<BTreeMap<String, Vec<u8>>> {
	if files.len() > MAX_FILES {
		return Err(user_error(
			"too_many_files",
			format!(
				"the source has {} files; the most is {MAX_FILES}",
				files.len()
			),
		));
	}
	let mut out = BTreeMap::new();
	let mut total = 0;
	for (path, content) in files {
		let path = normalize_path(&path)?;
		let bytes = content.into_bytes(&path)?;
		total += bytes.len();
		if total > MAX_SOURCE_BYTES {
			return Err(user_error(
				"source_too_large",
				format!(
					"the source is over {} MiB",
					MAX_SOURCE_BYTES / (1024 * 1024)
				),
			));
		}
		if out.insert(path.clone(), bytes).is_some() {
			return Err(user_error(
				"invalid_source",
				format!("{path} is in the source twice"),
			));
		}
	}
	Ok(out)
}

fn normalize_path(path: &str) -> Result<String> {
	let trimmed = path.strip_prefix("./").unwrap_or(path);
	let refuse = |why: &str| user_error("invalid_source", format!("source path {path:?} {why}"));
	if trimmed.is_empty() || trimmed.len() > 512 {
		return Err(refuse("must be 1 to 512 bytes"));
	}
	if trimmed.starts_with('/') || trimmed.contains('\\') || trimmed.contains('\0') {
		return Err(refuse("must be relative and use '/'"));
	}
	if trimmed
		.split('/')
		.any(|part| part.is_empty() || part == "." || part == "..")
	{
		return Err(refuse("must not have empty, '.' or '..' parts"));
	}
	let first = trimmed.split('/').next().unwrap_or_default();
	if first == "node_modules" || first == ".git" || trimmed == MANIFEST_PATH {
		return Err(refuse("is not allowed in a source"));
	}
	Ok(trimmed.to_owned())
}

/// The id of the release these files build: the first 16 hex characters of a
/// SHA-256 over the builder version and every path and content, in path order.
pub(crate) fn compute_release_id(files: &BTreeMap<String, Vec<u8>>) -> String {
	let mut hash = Sha256::new();
	let mut field = |bytes: &[u8]| {
		// Lengths keep a path from running into the content that follows it.
		hash.update((bytes.len() as u64).to_be_bytes());
		hash.update(bytes);
	};
	field(BUILDER_VERSION.as_bytes());
	for (path, content) in files {
		field(path.as_bytes());
		field(content);
	}
	hex::encode(hash.finalize())[..16].to_owned()
}

/// Checks what can be checked before a VM is started and returns the entry.
pub(crate) fn validate_source(files: &BTreeMap<String, Vec<u8>>) -> Result<String> {
	let package_json: Value = files
		.get("package.json")
		.and_then(|bytes| serde_json::from_slice(bytes).ok())
		.filter(Value::is_object)
		.ok_or_else(|| {
			user_error(
				"invalid_package_json",
				"the source needs a package.json that holds a JSON object",
			)
		})?;
	let dependencies: usize = ["dependencies", "devDependencies", "optionalDependencies"]
		.iter()
		.filter_map(|field| package_json[field].as_object())
		.map(serde_json::Map::len)
		.sum();
	if dependencies > MAX_DEPENDENCIES {
		return Err(user_error(
			"too_many_dependencies",
			format!(
				"package.json lists {dependencies} dependencies; the most is {MAX_DEPENDENCIES}"
			),
		));
	}
	find_entry(&package_json, files).ok_or_else(|| {
		user_error(
			"entry_not_found",
			"no entry file: set exports or main in package.json, or add src/index.ts or index.ts (.mjs and .js work too)",
		)
	})
}

/// The first of these that is a file in the source: `exports`, `main`,
/// `src/index.{ts,mjs,js}`, `index.{ts,mjs,js}`.
pub(crate) fn find_entry(
	package_json: &Value,
	files: &BTreeMap<String, Vec<u8>>,
) -> Option<String> {
	let exports = &package_json["exports"];
	let root = if exports["."].is_null() {
		exports
	} else {
		&exports["."]
	};
	let declared = [
		root,
		&root["import"],
		&root["default"],
		&package_json["main"],
	];
	let defaults = [
		"src/index.ts",
		"src/index.mjs",
		"src/index.js",
		"index.ts",
		"index.mjs",
		"index.js",
	];
	declared
		.into_iter()
		.filter_map(Value::as_str)
		.chain(defaults)
		.map(|path| path.strip_prefix("./").unwrap_or(path))
		.find(|path| files.contains_key(*path))
		.map(str::to_owned)
}

/// Points the named packages at the given tarballs: in `overrides`, and in the
/// dependencies that name them, because npm refuses an override that differs
/// from a direct dependency.
fn apply_npm_overrides(
	package_json: &[u8],
	overrides: &BTreeMap<String, String>,
) -> Result<Vec<u8>> {
	if overrides.is_empty() {
		return Ok(package_json.to_vec());
	}
	let mut package: Value = serde_json::from_slice(package_json)?;
	for (name, url) in overrides {
		for field in ["dependencies", "devDependencies"] {
			if let Some(spec) = package[field].get_mut(name) {
				*spec = json!(url);
			}
		}
		package["overrides"][name] = json!(url);
	}
	Ok(serde_json::to_vec_pretty(&package)?)
}

/// The test-only `DYNAMIC_APPS_NPM_OVERRIDES`: a JSON object of package name
/// to tarball URL, for RivetKit builds that are not on npm.
fn npm_overrides_from_env() -> BTreeMap<String, String> {
	let Ok(raw) = std::env::var("DYNAMIC_APPS_NPM_OVERRIDES") else {
		return BTreeMap::new();
	};
	serde_json::from_str(&raw).unwrap_or_else(|error| {
		tracing::warn!(
			?error,
			"DYNAMIC_APPS_NPM_OVERRIDES is not a JSON object of strings"
		);
		BTreeMap::new()
	})
}

/// A release's place in its one-way life.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum Release {
	#[default]
	Queued,
	Building,
	#[serde(rename_all = "camelCase")]
	Built {
		/// `sha256:<hex>` of the package, which is also where it is stored.
		digest: String,
		size_bytes: u64,
		/// The file a VM runs, relative to the package's root.
		entry: String,
	},
	Failed {
		code: String,
		message: String,
	},
}

impl Release {
	/// Moves to `building`. Answers false when a build is already running.
	pub(crate) fn begin_build(&mut self) -> Result<bool> {
		match self {
			Self::Built { .. } => Err(user_error(
				"release_already_built",
				"this release is built and cannot be built again",
			)),
			Self::Building => Ok(false),
			Self::Queued | Self::Failed { .. } => {
				*self = Self::Building;
				Ok(true)
			}
		}
	}

	/// Takes a package another app's release built.
	pub(crate) fn adopt(&mut self, digest: String, size_bytes: u64, entry: String) -> Result<()> {
		let adopted = Self::Built {
			digest,
			size_bytes,
			entry,
		};
		match self {
			Self::Built { .. } if *self == adopted => Ok(()),
			Self::Built { .. } => Err(user_error(
				"release_already_built",
				"this release is built from a different package",
			)),
			Self::Building => Err(user_error(
				"release_building",
				"this release is being built",
			)),
			Self::Queued | Self::Failed { .. } => {
				*self = adopted;
				Ok(())
			}
		}
	}
}

/// Why a build ended in `failed`.
#[derive(Debug)]
struct BuildFailure {
	code: &'static str,
	message: String,
}

impl fmt::Display for BuildFailure {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "{}: {}", self.code, self.message)
	}
}

impl std::error::Error for BuildFailure {}

fn fail(code: &'static str, message: impl Into<String>) -> anyhow::Error {
	anyhow::Error::new(BuildFailure {
		code,
		message: message.into(),
	})
}

/// Where built packages are stored. The `tempArtifact` actors in the service.
#[async_trait]
pub(crate) trait Artifacts: Send + Sync {
	async fn put(&self, digest: &str, bytes: &[u8]) -> Result<()>;
}

/// Receives what the build prints. The app's logs in the service.
#[async_trait]
pub(crate) trait BuildLog: Send + Sync {
	async fn write(&self, stream: &str, text: &str);
}

/// One build: the VM it runs in and where its results go.
pub(crate) struct Builder<'a> {
	pub(crate) vms: &'a dyn Vms,
	pub(crate) artifacts: &'a dyn Artifacts,
	pub(crate) log: &'a dyn BuildLog,
	pub(crate) app_id: &'a str,
	pub(crate) release_id: &'a str,
	pub(crate) npm_overrides: &'a BTreeMap<String, String>,
}

impl Builder<'_> {
	/// Builds `files` and returns `built` or `failed`. The VM is destroyed
	/// either way.
	pub(crate) async fn run(&self, files: BTreeMap<String, Vec<u8>>, entry: &str) -> Release {
		let key = vec![
			"dynamic-apps-build".to_owned(),
			self.app_id.to_owned(),
			self.release_id.to_owned(),
		];
		let outcome = self.steps(&key, files, entry).await;
		vms::destroy(self.vms, &key).await;
		match outcome {
			Ok(built) => built,
			Err(error) => {
				let (code, message) = match error.downcast_ref::<BuildFailure>() {
					Some(failure) => (failure.code, failure.message.clone()),
					None => ("build_failed", format!("{error:#}")),
				};
				self.log
					.write("stderr", &format!("build failed ({code}): {message}\n"))
					.await;
				Release::Failed {
					code: code.to_owned(),
					message,
				}
			}
		}
	}

	async fn steps(
		&self,
		key: &[String],
		mut files: BTreeMap<String, Vec<u8>>,
		entry: &str,
	) -> Result<Release> {
		self.vms
			.call(
				key,
				Some(&self.vm_config()),
				"v1.vm.lease",
				json!({ "ttlMs": BUILD_LEASE_MS }),
			)
			.await
			.context("start the build VM")?;

		if let Some(package_json) = files.get_mut("package.json") {
			*package_json = apply_npm_overrides(package_json, self.npm_overrides)?;
		}
		// The packer reads the package's name and version from this file.
		files.insert(
			MANIFEST_PATH.to_owned(),
			serde_json::to_vec(&json!({ "name": PACKAGE_NAME, "version": self.release_id }))?,
		);
		self.write_files(key, &files).await?;

		self.step(key, "install_failed", &["install"]).await?;
		let native = self.sh(key, FIND_NATIVE_ADDONS).await?;
		if native.exit_code != 0 {
			return Err(anyhow!(
				"the search for native addons failed: {}",
				native.stderr
			));
		}
		if !native.stdout.trim().is_empty() {
			return Err(fail(
				"native_addon_unsupported",
				format!(
					"native addons cannot run in a VM; the install left: {}",
					native
						.stdout
						.split_whitespace()
						.collect::<Vec<_>>()
						.join(", ")
				),
			));
		}
		self.step(
			key,
			"bundle_failed",
			&[
				"exec",
				"--yes",
				"--package",
				ESBUILD,
				"--",
				"esbuild",
				entry,
				"--bundle",
				"--format=esm",
				"--platform=node",
				"--target=node22",
				// Packages stay as they are in node_modules, which keeps
				// RivetKit's WASM file beside the code that loads it.
				"--packages=external",
				KEEP_ALIVE_BANNER,
				"--outfile=dist/main.mjs",
			],
		)
		.await?;
		// The flag replaces npm_config_omit, and without `optional` here the
		// prune would add every optional package the install left out.
		self.step(
			key,
			"prune_failed",
			&["prune", "--omit=dev", "--omit=optional"],
		)
		.await?;

		self.renew(key).await?;
		let packed = self.sh(key, &pack_script()).await?;
		if packed.exit_code != 0 {
			return Err(anyhow!("packing the app failed: {}", tail(&packed.stderr)));
		}
		let parts: Vec<&str> = packed.stdout.split_whitespace().collect();
		// Compressed parts past the cap cannot unpack to a package under it.
		if parts.len() * EXPORT_PART_BYTES > MAX_ARTIFACT_BYTES + EXPORT_PART_BYTES {
			return Err(artifact_too_large());
		}
		let mut archive = Vec::with_capacity(parts.len() * EXPORT_PART_BYTES);
		for part in parts {
			let encoded = vms::run(
				self.vms,
				key,
				"base64",
				&["-w0", &format!("{OUT_DIR}/{part}")],
				json!({}),
			)
			.await?;
			if encoded.exit_code != 0 {
				return Err(anyhow!("reading {part} failed: {}", tail(&encoded.stderr)));
			}
			archive.extend(
				STANDARD
					.decode(encoded.stdout.trim())
					.with_context(|| format!("decode {part}"))?,
			);
		}

		let (package, digest) = tokio::task::spawn_blocking(move || pack(&archive)).await??;
		self.artifacts.put(&digest, &package).await?;
		self.log
			.write(
				"stdout",
				&format!("built {digest}, {} bytes\n", package.len()),
			)
			.await;
		Ok(Release::Built {
			digest,
			size_bytes: package.len() as u64,
			entry: BUNDLE_PATH.to_owned(),
		})
	}

	fn vm_config(&self) -> Value {
		// npm reaches a tarball on this machine only through an exempt port.
		let loopback_ports: BTreeSet<u16> = self
			.npm_overrides
			.values()
			.filter_map(|url| reqwest::Url::parse(url).ok())
			.filter(|url| matches!(url.host_str(), Some("127.0.0.1" | "localhost")))
			.filter_map(|url| url.port_or_known_default())
			.collect();
		json!({
			"permissions": {
				"fs": "allow",
				"network": "allow",
				"childProcess": "allow",
				"process": "allow",
				"env": "allow",
			},
			"limits": {
				// npm outgrows the default heap, and the default CPU budget
				// ends a process after about 30 s of work.
				"jsRuntime": { "v8HeapLimitMb": 1024, "cpuTimeLimitMs": 0 },
				// The defaults are 64 MiB and 16,384 files. A RivetKit app's
				// install with npm's cache fills most of both.
				"resources": {
					"maxFilesystemBytes": BUILD_FILESYSTEM_BYTES,
					"maxInodeCount": BUILD_FILESYSTEM_FILES,
				},
			},
			"loopbackExemptPorts": loopback_ports,
		})
	}

	fn npm_env(&self) -> Value {
		let mut env = json!({ "npm_config_omit": "optional" });
		if !self.npm_overrides.is_empty() {
			// npm refuses tarball URLs without this.
			env["npm_config_allow_remote"] = json!("all");
		}
		env
	}

	async fn renew(&self, key: &[String]) -> Result<()> {
		self.vms
			.call(key, None, "v1.vm.lease", json!({ "ttlMs": BUILD_LEASE_MS }))
			.await
			.context("renew the build VM's lease")?;
		Ok(())
	}

	async fn sh(&self, key: &[String], script: &str) -> Result<RunOutput> {
		vms::run(
			self.vms,
			key,
			"sh",
			&["-c", script],
			json!({ "cwd": APP_DIR, "timeoutMs": STEP_TIMEOUT_MS }),
		)
		.await
	}

	/// Runs one npm command, sends what it printed to the log, and fails the
	/// build with the end of that output when the command fails.
	async fn step(&self, key: &[String], code: &'static str, args: &[&str]) -> Result<()> {
		self.renew(key).await?;
		self.log
			.write("stdout", &format!("$ npm {}\n", args.join(" ")))
			.await;
		let output = vms::run(
			self.vms,
			key,
			"npm",
			args,
			json!({ "cwd": APP_DIR, "env": self.npm_env(), "timeoutMs": STEP_TIMEOUT_MS }),
		)
		.await
		.map_err(|error| fail(code, format!("{error:#}")))?;
		let stdout = without_npm_timings(&output.stdout);
		let stderr = without_npm_timings(&output.stderr);
		self.log.write("stdout", &stdout).await;
		self.log.write("stderr", &stderr).await;
		if output.exit_code != 0 {
			return Err(fail(
				code,
				format!(
					"npm {} exited with code {}: {}",
					args[0],
					output.exit_code,
					tail(&format!("{stdout}\n{stderr}"))
				),
			));
		}
		Ok(())
	}

	async fn write_files(&self, key: &[String], files: &BTreeMap<String, Vec<u8>>) -> Result<()> {
		let mut batch = Vec::new();
		let mut batch_bytes = 0;
		for (path, content) in files {
			let target = format!("{APP_DIR}/{path}");
			if content.len() > WRITE_BATCH_BYTES {
				self.write_large_file(key, &target, content).await?;
				continue;
			}
			if batch_bytes + content.len() > WRITE_BATCH_BYTES {
				self.write_batch(key, std::mem::take(&mut batch)).await?;
				batch_bytes = 0;
			}
			batch_bytes += content.len();
			batch.push(json!({ "path": target, "content": FileContent::from_bytes(content) }));
		}
		self.write_batch(key, batch).await
	}

	async fn write_batch(&self, key: &[String], entries: Vec<Value>) -> Result<()> {
		if entries.is_empty() {
			return Ok(());
		}
		let written = self
			.vms
			.call(
				key,
				None,
				"v1.filesystem.writeFiles",
				json!({ "entries": entries }),
			)
			.await
			.context("write the source to the build VM")?;
		for file in written.as_array().into_iter().flatten() {
			if file["success"] != json!(true) {
				return Err(anyhow!(
					"the build VM did not write {}: {}",
					file["path"],
					file["error"]
				));
			}
		}
		Ok(())
	}

	/// A file too large for one action goes up in parts that the VM joins.
	async fn write_large_file(&self, key: &[String], target: &str, content: &[u8]) -> Result<()> {
		let mut parts = Vec::new();
		for (index, part) in content.chunks(WRITE_BATCH_BYTES).enumerate() {
			let path = format!("{target}.part{index:04}");
			self.write_batch(
				key,
				vec![json!({ "path": path, "content": FileContent::from_bytes(part) })],
			)
			.await?;
			parts.push(sh_quote(&path));
		}
		let parts = parts.join(" ");
		let joined = self
			.sh(
				key,
				&format!("cat {parts} > {} && rm {parts}", sh_quote(target)),
			)
			.await?;
		if joined.exit_code != 0 {
			return Err(anyhow!("joining {target} failed: {}", tail(&joined.stderr)));
		}
		Ok(())
	}
}

fn artifact_too_large() -> anyhow::Error {
	fail(
		"artifact_too_large",
		format!(
			"the built app is over {} MiB",
			MAX_ARTIFACT_BYTES / (1024 * 1024)
		),
	)
}

fn sh_quote(text: &str) -> String {
	format!("'{}'", text.replace('\'', "'\\''"))
}

/// The VM's npm prints a timing line for every step it takes. They bury the
/// lines a person wants.
fn without_npm_timings(text: &str) -> String {
	text.lines()
		.filter(|line| !(line.contains(" Completed in ") && line.ends_with("ms")))
		.flat_map(|line| [line, "\n"])
		.collect()
}

fn tail(text: &str) -> String {
	let text = text.trim();
	let mut start = text.len().saturating_sub(OUTPUT_TAIL_BYTES);
	while !text.is_char_boundary(start) {
		start += 1;
	}
	text[start..].to_owned()
}

/// Turns the app's gzipped tar into a package. Returns it with its digest.
fn pack(archive: &[u8]) -> Result<(Vec<u8>, String)> {
	let mut tar = Vec::new();
	flate2::read::GzDecoder::new(archive)
		.take(MAX_ARTIFACT_BYTES as u64 + 1)
		.read_to_end(&mut tar)
		.context("unpack the app's archive")?;
	if tar.len() > MAX_ARTIFACT_BYTES {
		return Err(artifact_too_large());
	}
	let (package, _) = agentos_vfs_core::package_format::pack::pack_aospkg_from_tar_bytes(&tar)
		.map_err(|error| anyhow!("pack the app: {error}"))?;
	if package.len() > MAX_ARTIFACT_BYTES {
		return Err(artifact_too_large());
	}
	let digest = format!("sha256:{}", hex::encode(Sha256::digest(&package)));
	Ok((package, digest))
}

struct ClientArtifacts(Client);

#[async_trait]
impl Artifacts for ClientArtifacts {
	async fn put(&self, digest: &str, bytes: &[u8]) -> Result<()> {
		let artifact = self.0.get_or_create(
			TEMP_ARTIFACT_ACTOR,
			vec![digest.to_owned()],
			Default::default(),
		)?;
		let begun = artifact
			.action("begin", vec![json!({ "sizeBytes": bytes.len() })])
			.await
			.context("begin the artifact upload")?;
		// The same source built before: the bytes are already stored.
		if begun["committed"] == json!(true) {
			return Ok(());
		}
		for (index, chunk) in bytes.chunks(TEMP_ARTIFACT_CHUNK_BYTES).enumerate() {
			artifact
				.action(
					"write",
					vec![json!({ "index": index, "data": STANDARD.encode(chunk) })],
				)
				.await
				.with_context(|| format!("upload artifact chunk {index}"))?;
		}
		artifact
			.action("commit", Vec::new())
			.await
			.context("commit the artifact")?;
		Ok(())
	}
}

/// Sends build output to the app's logs.
struct AppBuildLog {
	client: Client,
	app_id: String,
	release_id: String,
}

#[async_trait]
impl BuildLog for AppBuildLog {
	async fn write(&self, stream: &str, text: &str) {
		let mut rest = text;
		while !rest.is_empty() {
			let mut end = rest.len().min(LOG_BATCH_BYTES);
			while !rest.is_char_boundary(end) {
				end -= 1;
			}
			let (data, after) = rest.split_at(end);
			rest = after;
			let batch = json!({
				"labels": { "source": "build", "release": self.release_id },
				"entries": [{ "stream": stream, "timestampMs": now_ms(), "data": data }],
				"droppedLines": 0,
			});
			let sent = match self.client.get_or_create(
				LOGS_ACTOR,
				vec![self.app_id.clone()],
				Default::default(),
			) {
				Ok(logs) => logs.action("append", vec![batch]).await.map(|_| ()),
				Err(error) => Err(error),
			};
			if let Err(error) = sent {
				tracing::debug!(?error, "build output was not logged");
				return;
			}
		}
	}
}

fn now_ms() -> i64 {
	std::time::SystemTime::now()
		.duration_since(std::time::UNIX_EPOCH)
		.map_or(0, |elapsed| elapsed.as_millis() as i64)
}

type BoxFuture<T> = Pin<Box<dyn Future<Output = Result<T>> + Send>>;

pub struct ReleaseActor {
	/// One change of the release at a time.
	change: tokio::sync::Mutex<()>,
}

/// Starts the build of this release from its source. Answers at once with
/// `building`; `get` reports how it ends.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Build {
	pub files: SourceFiles,
}

impl Action for Build {
	type Output = Release;
	const NAME: &'static str = "build";
}

/// Marks this release built from a package another release built.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Adopt {
	pub digest: String,
	pub size_bytes: u64,
	pub entry: String,
}

impl Action for Adopt {
	type Output = Release;
	const NAME: &'static str = "adopt";
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Get {}

impl Action for Get {
	type Output = Release;
	const NAME: &'static str = "get";
}

/// Removes the actor. Called when the app is deleted. The package stays.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Destroy {}

impl Action for Destroy {
	type Output = ();
	const NAME: &'static str = "destroy";
}

#[async_trait]
impl Actor for ReleaseActor {
	type State = Release;
	type Input = ();
	type Actions = (Build, Adopt, Get, Destroy);
	type Events = ();
	type Queue = ();
	type ConnParams = ();
	type ConnState = ();
	type Action = action::Raw;

	async fn create_state(_ctx: &Ctx<Self>, _input: Self::Input) -> Result<Self::State> {
		Ok(Release::Queued)
	}

	async fn create(_ctx: &Ctx<Self>) -> Result<Self> {
		Ok(Self {
			change: tokio::sync::Mutex::new(()),
		})
	}

	async fn on_start(self: Arc<Self>, ctx: Ctx<Self>) -> Result<()> {
		// A build runs in this process's memory. `building` at start means the
		// process that ran it is gone.
		if *ctx.state() != Release::Building {
			return Ok(());
		}
		let failed = Release::Failed {
			code: "build_interrupted".to_owned(),
			message: "the build was interrupted; deploy again".to_owned(),
		};
		ctx.set_state(failed.clone());
		let (app_id, release_id) = key_parts(&ctx)?;
		let task_ctx = ctx.clone();
		ctx.wait_until(async move {
			notify_app(&task_ctx, &app_id, &release_id, &failed).await;
		});
		Ok(())
	}
}

fn key_parts(ctx: &Ctx<ReleaseActor>) -> Result<(String, String)> {
	match ctx.key().as_slice() {
		[ActorKeySegment::String(app_id), ActorKeySegment::String(release_id)] => {
			Ok((app_id.clone(), release_id.clone()))
		}
		_ => Err(user_error(
			"invalid_key",
			"a release's key is [appId, releaseId]",
		)),
	}
}

/// Tells the app actor how the build ended. The app shows `building` until
/// this arrives, so it is tried more than once.
async fn notify_app(ctx: &Ctx<ReleaseActor>, app_id: &str, release_id: &str, release: &Release) {
	let input = json!({ "releaseId": release_id, "release": release });
	for attempt in 1..=3 {
		let sent = match ctx.client().and_then(|client| {
			client.get(APP_ACTOR, vec![app_id.to_owned()], GetOptions::default())
		}) {
			Ok(app) => app
				.action("releaseBuilt", vec![input.clone()])
				.await
				.map(|_| ()),
			Err(error) => Err(error),
		};
		match sent {
			Ok(()) => return,
			Err(error) => {
				tracing::warn!(
					?error,
					app_id,
					release_id,
					attempt,
					"the app was not told its build ended"
				);
				tokio::time::sleep(Duration::from_secs(1)).await;
			}
		}
	}
}

impl Handles<Build> for ReleaseActor {
	type Future = BoxFuture<Release>;

	fn handle(self: Arc<Self>, ctx: Ctx<Self>, action: Build) -> Self::Future {
		Box::pin(async move {
			let _change = self.change.lock().await;
			let (app_id, release_id) = key_parts(&ctx)?;
			let files = source_bytes(action.files)?;
			let entry = validate_source(&files)?;
			if compute_release_id(&files) != release_id {
				return Err(user_error(
					"release_id_mismatch",
					"these files are not the source of this release",
				));
			}
			let mut release = ctx.state().clone();
			if !release.begin_build()? {
				return Ok(release);
			}
			ctx.set_state(release.clone());

			let awake = ctx.keep_awake_region();
			let task_ctx = ctx.clone();
			ctx.wait_until(async move {
				// The actor must not sleep while the build runs in its memory.
				let _awake = awake;
				let built = match task_ctx.client() {
					Ok(client) => {
						let overrides = npm_overrides_from_env();
						Builder {
							vms: &ClientVms(client.clone()),
							artifacts: &ClientArtifacts(client.clone()),
							log: &AppBuildLog {
								client,
								app_id: app_id.clone(),
								release_id: release_id.clone(),
							},
							app_id: &app_id,
							release_id: &release_id,
							npm_overrides: &overrides,
						}
						.run(files, &entry)
						.await
					}
					Err(error) => Release::Failed {
						code: "build_failed".to_owned(),
						message: format!("{error:#}"),
					},
				};
				task_ctx.set_state(built.clone());
				notify_app(&task_ctx, &app_id, &release_id, &built).await;
			});
			Ok(release)
		})
	}
}

impl Handles<Adopt> for ReleaseActor {
	type Future = BoxFuture<Release>;

	fn handle(self: Arc<Self>, ctx: Ctx<Self>, action: Adopt) -> Self::Future {
		Box::pin(async move {
			let _change = self.change.lock().await;
			let mut release = ctx.state().clone();
			release.adopt(action.digest, action.size_bytes, action.entry)?;
			ctx.set_state(release.clone());
			Ok(release)
		})
	}
}

impl Handles<Get> for ReleaseActor {
	type Future = BoxFuture<Release>;

	fn handle(self: Arc<Self>, ctx: Ctx<Self>, _action: Get) -> Self::Future {
		Box::pin(async move { Ok(ctx.state().clone()) })
	}
}

impl Handles<Destroy> for ReleaseActor {
	type Future = BoxFuture<()>;

	fn handle(self: Arc<Self>, ctx: Ctx<Self>, _action: Destroy) -> Self::Future {
		Box::pin(async move { ctx.destroy() })
	}
}

#[cfg(test)]
#[path = "../tests/unit/release.rs"]
mod tests;
