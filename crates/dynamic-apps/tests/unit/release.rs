use std::io::Write;
use std::sync::Mutex;

use super::*;

fn files(entries: &[(&str, &str)]) -> BTreeMap<String, Vec<u8>> {
	entries
		.iter()
		.map(|(path, content)| ((*path).to_owned(), content.as_bytes().to_vec()))
		.collect()
}

fn source(entries: &[(&str, &str)]) -> SourceFiles {
	entries
		.iter()
		.map(|(path, content)| ((*path).to_owned(), FileContent::Text((*content).to_owned())))
		.collect()
}

fn error_code(error: &anyhow::Error) -> String {
	let error = rivet_error::RivetError::extract(error);
	format!("{}.{}", error.group(), error.code())
}

#[test]
fn the_same_files_give_the_same_release_id() {
	let app = [("package.json", "{}"), ("src/index.ts", "export {}")];
	let id = compute_release_id(&files(&app));
	assert_eq!(id.len(), 16);
	assert!(id.bytes().all(|byte| byte.is_ascii_hexdigit()));

	// The order files were given in does not matter.
	let reversed = [("src/index.ts", "export {}"), ("package.json", "{}")];
	assert_eq!(compute_release_id(&files(&reversed)), id);

	// A changed content, a changed path and a moved boundary all change it.
	for other in [
		[("package.json", "{}"), ("src/index.ts", "export {};")],
		[("package.json", "{}"), ("src/main.ts", "export {}")],
		[("package.json", "{}s"), ("rc/index.ts", "export {}")],
	] {
		assert_ne!(compute_release_id(&files(&other)), id);
	}
}

#[test]
fn a_source_over_4_mib_is_refused() {
	let half = "x".repeat(MAX_SOURCE_BYTES / 2);
	let fits = source(&[
		("package.json", "{}"),
		("a.txt", &half),
		("b.txt", &half[2..]),
	]);
	assert_eq!(
		source_bytes(fits)
			.unwrap()
			.values()
			.map(Vec::len)
			.sum::<usize>(),
		MAX_SOURCE_BYTES
	);

	let over = source(&[("package.json", "{}"), ("a.txt", &half), ("b.txt", &half)]);
	let error = source_bytes(over).unwrap_err();
	assert_eq!(error_code(&error), "user.source_too_large");

	let many: SourceFiles = (0..=MAX_FILES)
		.map(|index| (format!("f{index}.txt"), FileContent::Text(String::new())))
		.collect();
	assert_eq!(
		error_code(&source_bytes(many).unwrap_err()),
		"user.too_many_files"
	);
}

#[test]
fn source_paths_stay_inside_the_app() {
	for path in [
		"../x",
		"/etc/passwd",
		"a//b",
		"a/./b",
		"a\\b",
		"node_modules/x/index.js",
		".git/config",
		"agentos-package.json",
		"",
	] {
		let error = source_bytes(source(&[(path, "x")])).expect_err(path);
		assert_eq!(error_code(&error), "user.invalid_source", "{path}");
	}
	let kept = source_bytes(source(&[("./src/index.ts", "x")])).unwrap();
	assert!(kept.contains_key("src/index.ts"));

	// Bytes arrive as CBOR bytes or in the tagged JSON form.
	let mut binary = SourceFiles::new();
	binary.insert("a.bin".into(), FileContent::Bytes(vec![0, 255]));
	binary.insert(
		"b.bin".into(),
		FileContent::Tagged("$Uint8Array".into(), "AP8=".into()),
	);
	let decoded = source_bytes(binary).unwrap();
	assert_eq!(decoded["a.bin"], decoded["b.bin"]);
	assert_eq!(decoded["a.bin"], [0, 255]);
}

#[test]
fn entry_discovery_follows_exports_main_then_the_defaults() {
	let all = files(&[
		("server.ts", ""),
		("lib/main.js", ""),
		("src/index.ts", ""),
		("src/index.js", ""),
		("index.mjs", ""),
	]);
	let entry =
		|package_json: Value, files: &BTreeMap<String, Vec<u8>>| find_entry(&package_json, files);

	assert_eq!(
		entry(
			json!({ "exports": "./server.ts", "main": "lib/main.js" }),
			&all
		)
		.as_deref(),
		Some("server.ts")
	);
	assert_eq!(
		entry(json!({ "exports": { ".": "./server.ts" } }), &all).as_deref(),
		Some("server.ts")
	);
	assert_eq!(
		entry(
			json!({ "exports": { ".": { "import": "./server.ts" } } }),
			&all
		)
		.as_deref(),
		Some("server.ts")
	);
	assert_eq!(
		entry(json!({ "main": "./lib/main.js" }), &all).as_deref(),
		Some("lib/main.js")
	);
	// `exports` and `main` that name a build output not in the source are skipped.
	assert_eq!(
		entry(
			json!({ "exports": "./dist/index.js", "main": "dist/index.js" }),
			&all
		)
		.as_deref(),
		Some("src/index.ts")
	);
	let mut rest = all.clone();
	rest.remove("src/index.ts");
	assert_eq!(entry(json!({}), &rest).as_deref(), Some("src/index.js"));
	rest.remove("src/index.js");
	assert_eq!(entry(json!({}), &rest).as_deref(), Some("index.mjs"));
	rest.remove("index.mjs");
	assert_eq!(entry(json!({}), &rest), None);

	let no_entry = files(&[("package.json", "{}"), ("readme.md", "")]);
	assert_eq!(
		error_code(&validate_source(&no_entry).unwrap_err()),
		"user.entry_not_found"
	);
	let no_package = files(&[("index.ts", "")]);
	assert_eq!(
		error_code(&validate_source(&no_package).unwrap_err()),
		"user.invalid_package_json"
	);
	let dependencies: serde_json::Map<String, Value> = (0..=MAX_DEPENDENCIES)
		.map(|index| (format!("dep-{index}"), json!("1.0.0")))
		.collect();
	let heavy = files(&[
		(
			"package.json",
			&json!({ "dependencies": dependencies }).to_string(),
		),
		("index.ts", ""),
	]);
	assert_eq!(
		error_code(&validate_source(&heavy).unwrap_err()),
		"user.too_many_dependencies"
	);
}

/// What the stub VM was asked to do, in order.
#[derive(Debug, Clone)]
struct Call {
	key: Vec<String>,
	created: bool,
	action: String,
	input: Value,
}

impl Call {
	/// The command line of a `v1.process.run` call.
	fn command(&self) -> String {
		let args: Vec<&str> = self.input["args"]
			.as_array()
			.into_iter()
			.flatten()
			.filter_map(Value::as_str)
			.collect();
		format!(
			"{} {}",
			self.input["command"].as_str().unwrap_or_default(),
			args.join(" ")
		)
	}
}

/// A VM that answers each command from `answer`: exit code, stdout, stderr.
struct StubVms<F> {
	calls: Mutex<Vec<Call>>,
	answer: F,
}

impl<F: Fn(&str) -> (i64, String, String) + Send + Sync + 'static> StubVms<F> {
	fn new(answer: F) -> Self {
		Self {
			calls: Mutex::new(Vec::new()),
			answer,
		}
	}

	fn calls(&self) -> Vec<Call> {
		self.calls.lock().unwrap().clone()
	}

	fn commands(&self) -> Vec<String> {
		self.calls()
			.iter()
			.filter(|call| call.action == "v1.process.run")
			.map(Call::command)
			.collect()
	}
}

#[async_trait]
impl<F: Fn(&str) -> (i64, String, String) + Send + Sync + 'static> Vms for StubVms<F> {
	async fn call(
		&self,
		key: &[String],
		config: Option<&Value>,
		action: &str,
		input: Value,
	) -> Result<Value> {
		let call = Call {
			key: key.to_vec(),
			created: config.is_some(),
			action: action.to_owned(),
			input: input.clone(),
		};
		let command = call.command();
		self.calls.lock().unwrap().push(call);
		Ok(match action {
			"v1.vm.lease" => json!({ "expiresAtMs": 1, "processes": 0 }),
			"v1.filesystem.writeFiles" => input["entries"]
				.as_array()
				.unwrap()
				.iter()
				.map(|entry| json!({ "path": entry["path"], "success": true }))
				.collect(),
			"v1.process.run" => {
				let (exit_code, stdout, stderr) = (self.answer)(&command);
				json!({ "status": { "exitCode": exit_code }, "stdout": stdout, "stderr": stderr })
			}
			other => panic!("unexpected action {other}"),
		})
	}
}

#[derive(Default)]
struct StubArtifacts(Mutex<Vec<(String, Vec<u8>)>>);

#[async_trait]
impl Artifacts for StubArtifacts {
	async fn put(&self, digest: &str, bytes: &[u8]) -> Result<()> {
		self.0
			.lock()
			.unwrap()
			.push((digest.to_owned(), bytes.to_vec()));
		Ok(())
	}
}

#[derive(Default)]
struct StubLog(Mutex<String>);

#[async_trait]
impl BuildLog for StubLog {
	async fn write(&self, _stream: &str, text: &str) {
		self.0.lock().unwrap().push_str(text);
	}
}

async fn build<F: Fn(&str) -> (i64, String, String) + Send + Sync + 'static>(
	vms: &StubVms<F>,
	artifacts: &StubArtifacts,
	log: &StubLog,
	overrides: &BTreeMap<String, String>,
) -> Release {
	let app = files(&[
		(
			"package.json",
			r#"{ "dependencies": { "rivetkit": "3.1.2" } }"#,
		),
		("src/index.ts", "export {}"),
	]);
	Builder {
		vms,
		artifacts,
		log,
		app_id: "acme",
		release_id: "0123456789abcdef",
		npm_overrides: overrides,
	}
	.run(app, "src/index.ts")
	.await
}

fn ok(stdout: &str) -> (i64, String, String) {
	(0, stdout.to_owned(), String::new())
}

#[tokio::test]
async fn a_failed_install_ends_in_failed_with_the_npm_output_tail() {
	let vms = StubVms::new(|command| {
		assert_eq!(
			command, "npm install",
			"nothing runs after a failed install"
		);
		(
			1,
			String::new(),
			"npm:load Completed in 23ms\ncode E404\n404 Not Found - GET https://registry.npmjs.org/nope\n".to_owned(),
		)
	});
	let (artifacts, log) = (StubArtifacts::default(), StubLog::default());

	let release = build(&vms, &artifacts, &log, &BTreeMap::new()).await;

	let Release::Failed { code, message } = release else {
		panic!("expected a failed release, got {release:?}");
	};
	assert_eq!(code, "install_failed");
	assert!(
		message.starts_with("npm install exited with code 1"),
		"{message}"
	);
	assert!(
		message.ends_with("404 Not Found - GET https://registry.npmjs.org/nope"),
		"{message}"
	);
	assert!(!message.contains("Completed in"), "{message}");
	assert!(artifacts.0.lock().unwrap().is_empty());
	// The output reached the log, and the VM was destroyed.
	assert!(log.0.lock().unwrap().contains("code E404"));
	let last = vms.calls().pop().unwrap();
	assert_eq!(
		(last.action.as_str(), &last.input),
		("v1.vm.lease", &json!({ "ttlMs": 0 }))
	);
}

/// The app's gzipped tar as the VM would produce it, as base64 parts.
fn packed_parts() -> Vec<String> {
	let mut tar = tar::Builder::new(Vec::new());
	for (path, content) in [
		("./package.json", "{}"),
		(
			"./agentos-package.json",
			r#"{ "name": "dynamic-app", "version": "0123456789abcdef" }"#,
		),
		("./dist/main.mjs", "console.log('app')"),
	] {
		let mut header = tar::Header::new_gnu();
		header.set_size(content.len() as u64);
		header.set_mode(0o644);
		header.set_cksum();
		tar.append_data(&mut header, path, content.as_bytes())
			.unwrap();
	}
	let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
	gzip.write_all(&tar.into_inner().unwrap()).unwrap();
	let archive = gzip.finish().unwrap();
	archive
		.chunks(archive.len() / 2 + 1)
		.map(|part| STANDARD.encode(part))
		.collect()
}

#[tokio::test]
async fn a_build_installs_bundles_packs_and_stores_the_package() {
	let parts = packed_parts();
	let vms = StubVms::new(move |command| match command {
		"npm install" => ok("added 1 package"),
		command if command.starts_with("npm exec") => ok(""),
		"npm prune --omit=dev --omit=optional" => ok(""),
		command if command.contains("find . -name '*.node'") => ok(""),
		command if command.contains("tar --sort=name") => ok("part.aa\npart.ab\n"),
		"base64 -w0 /tmp/dynamic-apps-out/part.aa" => ok(&parts[0]),
		"base64 -w0 /tmp/dynamic-apps-out/part.ab" => ok(&parts[1]),
		other => panic!("unexpected command {other}"),
	});
	let (artifacts, log) = (StubArtifacts::default(), StubLog::default());
	let overrides = BTreeMap::from([(
		"rivetkit".to_owned(),
		"http://127.0.0.1:27423/rivetkit.tgz".to_owned(),
	)]);

	let release = build(&vms, &artifacts, &log, &overrides).await;

	let stored = artifacts.0.lock().unwrap().clone();
	let [(digest, package)] = &stored[..] else {
		panic!("expected one stored package, got {}", stored.len());
	};
	assert_eq!(
		release,
		Release::Built {
			digest: digest.clone(),
			size_bytes: package.len() as u64,
			entry: "dist/main.mjs".into(),
		}
	);
	assert_eq!(
		*digest,
		format!("sha256:{}", hex::encode(Sha256::digest(package)))
	);

	let calls = vms.calls();
	// The VM is created by the first call, which takes the lease.
	assert!(calls[0].created && calls[0].action == "v1.vm.lease");
	assert_eq!(
		calls[0].key,
		["dynamic-apps-build", "acme", "0123456789abcdef"]
	);
	assert!(calls[1..].iter().all(|call| !call.created));
	// The source goes up with the manifest and with the override applied.
	let written = &calls[1].input["entries"];
	let content_of = |path: &str| {
		written
			.as_array()
			.unwrap()
			.iter()
			.find(|entry| entry["path"] == path)
			.unwrap_or_else(|| panic!("{path} was not written"))["content"]
			.as_str()
			.unwrap()
			.to_owned()
	};
	assert_eq!(
		serde_json::from_str::<Value>(&content_of("/app/agentos-package.json")).unwrap(),
		json!({ "name": "dynamic-app", "version": "0123456789abcdef" })
	);
	let package_json: Value = serde_json::from_str(&content_of("/app/package.json")).unwrap();
	assert_eq!(
		package_json["dependencies"]["rivetkit"],
		"http://127.0.0.1:27423/rivetkit.tgz"
	);
	assert_eq!(
		package_json["overrides"]["rivetkit"],
		"http://127.0.0.1:27423/rivetkit.tgz"
	);

	let commands = vms.commands();
	assert_eq!(commands[0], "npm install");
	assert!(commands[1].contains("rivetkit-napi-"), "{}", commands[1]);
	assert_eq!(
		commands[2],
		format!(
			"npm exec --yes --package {ESBUILD} -- esbuild src/index.ts --bundle --minify \
			 --format=esm --platform=node --target=node22 \
			 --external:@rivetkit/rivetkit-wasm --external:@rivetkit/rivetkit-napi \
			 --external:@rivetkit/engine-cli {BUNDLE_BANNER} --outfile=dist/main.mjs"
		)
	);
	assert_eq!(commands[3], "npm prune --omit=dev --omit=optional");
	let install = calls
		.iter()
		.find(|call| call.command() == "npm install")
		.unwrap();
	assert_eq!(
		install.input["options"],
		json!({
			"cwd": "/app",
			"env": { "npm_config_omit": "optional", "npm_config_allow_remote": "all" },
			"timeoutMs": 300_000,
		})
	);
	// The VM may reach the tarball's loopback port, and is destroyed at the end.
	let config = Builder {
		vms: &vms,
		artifacts: &artifacts,
		log: &log,
		app_id: "acme",
		release_id: "0123456789abcdef",
		npm_overrides: &overrides,
	}
	.vm_config();
	assert_eq!(config["loopbackExemptPorts"], json!([27423]));
	assert_eq!(calls.last().unwrap().input, json!({ "ttlMs": 0 }));
}

#[tokio::test]
async fn a_native_addon_left_after_the_install_fails_the_build() {
	let vms = StubVms::new(|command| match command {
		"npm install" => ok(""),
		_ => ok("./node_modules/sharp/build/Release/sharp.node\n"),
	});
	let (artifacts, log) = (StubArtifacts::default(), StubLog::default());

	let release = build(&vms, &artifacts, &log, &BTreeMap::new()).await;

	let Release::Failed { code, message } = release else {
		panic!("expected a failed release, got {release:?}");
	};
	assert_eq!(code, "native_addon_unsupported");
	assert!(message.contains("sharp.node"), "{message}");
	assert_eq!(vms.commands().len(), 2, "the build stops at the addon");
}

#[test]
fn adopt_marks_a_release_built_without_a_build() {
	let mut release = Release::Queued;
	release
		.adopt("sha256:aa".into(), 42, "dist/main.mjs".into())
		.unwrap();
	assert_eq!(
		serde_json::to_value(&release).unwrap(),
		json!({ "status": "built", "digest": "sha256:aa", "sizeBytes": 42, "entry": "dist/main.mjs" })
	);

	// The same package again changes nothing. Another one is refused.
	release
		.adopt("sha256:aa".into(), 42, "dist/main.mjs".into())
		.unwrap();
	let error = release
		.adopt("sha256:bb".into(), 42, "dist/main.mjs".into())
		.unwrap_err();
	assert_eq!(error_code(&error), "user.release_already_built");

	let mut building = Release::Building;
	let error = building
		.adopt("sha256:aa".into(), 42, "dist/main.mjs".into())
		.unwrap_err();
	assert_eq!(error_code(&error), "user.release_building");
}

#[test]
fn a_built_release_refuses_a_second_build() {
	let mut release = Release::Built {
		digest: "sha256:aa".into(),
		size_bytes: 42,
		entry: "dist/main.mjs".into(),
	};
	let before = release.clone();
	assert_eq!(
		error_code(&release.begin_build().unwrap_err()),
		"user.release_already_built"
	);
	assert_eq!(release, before);

	// A build starts from queued or failed, and a running build is not started twice.
	let mut queued = Release::Queued;
	assert!(queued.begin_build().unwrap());
	assert_eq!(queued, Release::Building);
	assert!(!queued.begin_build().unwrap());
	let mut failed = Release::Failed {
		code: "install_failed".into(),
		message: "x".into(),
	};
	assert!(failed.begin_build().unwrap());
}

#[test]
fn actions_decode_from_the_arguments_clients_send() {
	#[derive(Serialize)]
	struct BuildArg {
		files: BTreeMap<String, serde_bytes::ByteBuf>,
	}
	// A JavaScript client sends a `Uint8Array` as CBOR bytes.
	let bytes = rivetkit::action::encode_positional(&vec![BuildArg {
		files: BTreeMap::from([("a.bin".to_owned(), serde_bytes::ByteBuf::from(vec![0, 255]))]),
	}])
	.unwrap();
	let build: Build = rivetkit::action::decode_positional(&bytes).unwrap();
	assert_eq!(build.files["a.bin"], FileContent::Bytes(vec![0, 255]));

	// The app actor sends text as text and bytes in the tagged form.
	let json = rivetkit::action::encode_positional(&json!([{
		"files": { "index.ts": "export {}", "a.bin": FileContent::from_bytes(&[0, 255]) },
	}]))
	.unwrap();
	let build: Build = rivetkit::action::decode_positional(&json).unwrap();
	assert_eq!(
		build.files["index.ts"],
		FileContent::Text("export {}".into())
	);
	assert_eq!(source_bytes(build.files).unwrap()["a.bin"], [0, 255]);

	let adopt: Adopt = rivetkit::action::decode_positional(
		&rivetkit::action::encode_positional(&json!([{
			"digest": "sha256:aa", "sizeBytes": 42, "entry": "dist/main.mjs",
		}]))
		.unwrap(),
	)
	.unwrap();
	assert_eq!(adopt.size_bytes, 42);
	rivetkit::action::decode_positional::<Get>(&[]).unwrap();
}
