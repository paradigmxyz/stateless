#!/usr/bin/env bash

guest_config() {
    case "${1:?zkVM name is required}" in
        openvm)
            ZKVM_VERSION="v2.1.0-preview"
            COMPILER_IMAGE="ghcr.io/eth-act/ere/ere-compiler-openvm:0.20.4@sha256:9e13aed2b999b6b20f8986a6fed80c99ef25533cb2ba13969124538fc71f9ece"
            SERVER_IMAGE="ghcr.io/eth-act/ere/ere-server-openvm:0.20.4@sha256:2c74729260a8e36b78afc847ceec2dafa3e1b48167bf738c2a1c172cd8a580cc"
            ;;
        pico)
            ZKVM_VERSION="v3.1.5"
            COMPILER_IMAGE="ghcr.io/eth-act/ere/ere-compiler-pico:0.20.4@sha256:867c76a27d48d73727e89a696884f6dd2cad995df3943e3bc8c00ae72bbca2a3"
            SERVER_IMAGE="ghcr.io/eth-act/ere/ere-server-pico:0.20.4@sha256:0a57480500b2678f6e64c885c08731f60a35c310c4b7de1bd2f00e239ae59bd1"
            ;;
        sp1)
            ZKVM_VERSION="v6.9.0"
            COMPILER_IMAGE="ghcr.io/eth-act/ere/ere-compiler-sp1:0.20.4@sha256:b2a094ec84b71b786e6fdc3f40f8f8fd34a5f54d92d2aceffd735b1042c908da"
            SERVER_IMAGE="ghcr.io/eth-act/ere/ere-server-sp1:0.20.4@sha256:8ee8245fe5c0b9e437c3dcb7b85c2b2167bdd5e08c3ca2ef0e7ef4c2961d301b"
            ;;
        zisk)
            ZKVM_VERSION="v1.4.0-alpha"
            COMPILER_IMAGE="ghcr.io/eth-act/ere/ere-compiler-zisk:0.20.4@sha256:438b37a8887f0204662632f038ee16d735ce22d5f24d0c65aa7a3dd763de5d3b"
            SERVER_IMAGE="ghcr.io/eth-act/ere/ere-server-zisk:0.20.4@sha256:0f2dd3a58374f4d994a2d439f9f78fdd9db71eddd4105847f36c5421d57fc23e"
            ;;
        *)
            echo "unsupported zkVM: $1" >&2
            return 2
            ;;
    esac

    ZKVM="$1"
    ARTIFACT_NAME="stateless-validator-reth-${ZKVM}-${ZKVM_VERSION}"
    export ZKVM ZKVM_VERSION COMPILER_IMAGE SERVER_IMAGE ARTIFACT_NAME
}
