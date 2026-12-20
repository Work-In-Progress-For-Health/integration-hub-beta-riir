.PHONY: smoke test-changed gate install-hooks ci-minimum-supported-rust-version test-coverage test-benchmarks

smoke:
	cargo xtask gate --tier smoke

test-changed:
	cargo xtask gate --tier smoke --changed

gate:
	cargo xtask gate

install-hooks:
	cargo xtask install-hooks

ci-minimum-supported-rust-version:
	bin/make-ci-minimum-supported-rust-version

test-coverage:
	bin/test-coverage

test-benchmarks:
	bin/test-benchmarks
