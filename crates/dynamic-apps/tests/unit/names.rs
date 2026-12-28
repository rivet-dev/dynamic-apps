use super::*;

#[test]
fn app_ids_outside_the_pattern_are_refused() {
	for app_id in ["a", "acme", "acme-staging-2", "0", &"a".repeat(48)] {
		validate_app_id(app_id).unwrap_or_else(|error| panic!("{app_id:?}: {error}"));
	}
	for app_id in [
		"",
		"Acme",
		"acme_staging",
		"acme.staging",
		"acme staging",
		"acme/x",
		"acme-",
		"ácme",
		&"a".repeat(49),
	] {
		let error = validate_app_id(app_id).expect_err(app_id);
		assert!(error.to_string().contains("app id"), "{error}");
	}
}

#[test]
fn every_valid_app_id_gives_a_valid_namespace_name() {
	// The Engine takes DNS labels of at most 63 characters.
	let longest = namespace(&"a".repeat(48));
	assert_eq!(longest.len(), 60);
	assert_eq!(namespace("acme"), "dynamic-app-acme");
}

#[test]
fn a_reused_id_never_shares_a_namespace_with_another_app() {
	assert_eq!(numbered_namespace("shop", 1), "dynamic-app-shop");
	assert_eq!(numbered_namespace("shop", 2), "dynamic-app2-shop");
	assert_eq!(namespace("shop-2"), "dynamic-app-shop-2");
	assert_eq!(namespace("2-shop"), "dynamic-app-2-shop");
	// The Engine takes names of at most 63 bytes.
	let longest = numbered_namespace(&"a".repeat(MAX_APP_ID_BYTES), MAX_NAMESPACE_NUMBER);
	assert!(longest.len() <= 63);
	for name in ["dynamic-app-shop", "dynamic-app2-shop", &longest] {
		assert!(is_app_namespace(name), "{name}");
	}
	for name in [
		"default",
		"dynamic-app",
		"dynamic-app-",
		"dynamic-apps-x",
		"x-dynamic-app-y",
	] {
		assert!(!is_app_namespace(name), "{name}");
	}
}

#[test]
fn an_apps_url_is_a_subdomain_of_the_configured_one() {
	let http = AppHttp::parse("http://localhost:6420").unwrap();
	assert_eq!(http.hostname("shop"), "shop.localhost");
	assert_eq!(http.url("shop"), "http://shop.localhost:6420");
	let http = AppHttp::parse("https://example.app/").unwrap();
	assert_eq!(http.url("shop"), "https://shop.example.app");
	for wrong in [
		"example.app",
		"ftp://example.app",
		"https://example.app/apps",
		"https://example.app?a=b",
		"https://user@example.app",
		"http://127.0.0.1:6420",
	] {
		assert!(AppHttp::parse(wrong).is_err(), "{wrong}");
	}
}
