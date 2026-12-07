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
