//! OpenVM Reth stateless validator guest program.

use ere_platform_openvm::OpenVMPlatform;
use stateless_validator_reth::guest::entrypoint;

fn main() {
    entrypoint::<OpenVMPlatform>();
}
