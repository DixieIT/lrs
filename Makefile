.PHONY: inspect verify arch contract test build

# The inspectable contract. No prose, just the system surface.
inspect:
	@cat contracts.inspect

arch:
	@cargo xtask arch

contract:
	@cargo xtask inspect --check

test:
	@cargo test --workspace

build:
	@cargo build --workspace

verify:
	@./verify.sh
