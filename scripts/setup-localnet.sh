#!/bin/bash

set -euo pipefail

SUI_BINARY_VERSION="${SUI_BINARY_VERSION:-1.48.0}"
SUI_NETWORK_RELEASE="${SUI_NETWORK_RELEASE:-testnet}"
EPOCH_DURATION_MS="${EPOCH_DURATION_MS:-10000}"
POSTGRES_PORT="${POSTGRES_PORT:-5432}"
POSTGRES_USER="${POSTGRES_USER:-postgres}"
POSTGRES_PASSWORD="${POSTGRES_PASSWORD:-postgrespw}"
POSTGRES_DB="${POSTGRES_DB:-sui_indexer_v2}"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
POSTGRES_CONTAINER_NAME="sui-postgres"
SUI_BINARY_PATH="sui"

log() {
    echo "[$(date '+%Y-%m-%d %H:%M:%S')] $*"
}

cleanup() {
    log "Cleaning up..."
    
    if pgrep -f "./sui start" > /dev/null 2>&1; then
        log "Stopping Sui network..."
        pkill -f "./sui start" || true
    fi
    
    # Check if container exists (running or stopped)
    if docker ps -aq -f name="${POSTGRES_CONTAINER_NAME}" | grep -q .; then
        if docker ps -q -f name="${POSTGRES_CONTAINER_NAME}" | grep -q .; then
            log "Stopping running PostgreSQL container..."
            docker stop "${POSTGRES_CONTAINER_NAME}" > /dev/null 2>&1 || true
        fi
        log "Removing PostgreSQL container..."
        docker rm "${POSTGRES_CONTAINER_NAME}" > /dev/null 2>&1 || true
    fi
}

trap cleanup EXIT INT TERM

container_exists() {
    docker ps -aq -f name="${POSTGRES_CONTAINER_NAME}" | grep -q .
}

container_running() {
    docker ps -q -f name="${POSTGRES_CONTAINER_NAME}" | grep -q .
}

setup_postgres() {
    log "Setting up PostgreSQL database..."
    
    if container_exists; then
        if container_running; then
            log "PostgreSQL container running, stopping it first..."
            docker stop "${POSTGRES_CONTAINER_NAME}" > /dev/null 2>&1
        fi
        log "Removing existing PostgreSQL container..."
        docker rm "${POSTGRES_CONTAINER_NAME}" > /dev/null 2>&1
    fi
    
    log "Starting new PostgreSQL container..."
    docker run -d \
        --name "${POSTGRES_CONTAINER_NAME}" \
        -e POSTGRES_USER="${POSTGRES_USER}" \
        -e POSTGRES_PASSWORD="${POSTGRES_PASSWORD}" \
        -e POSTGRES_DB="${POSTGRES_DB}" \
        -e POSTGRES_HOST_AUTH_METHOD=trust \
        -p "${POSTGRES_PORT}:5432" \
        --health-cmd="pg_isready -U ${POSTGRES_USER}" \
        --health-interval=10s \
        --health-timeout=5s \
        --health-retries=5 \
        postgres:latest > /dev/null
    
    wait_for_postgres
}

wait_for_postgres() {
    log "Waiting for PostgreSQL to be ready..."
    local max_attempts=30
    local attempt=0
    
    while [ $attempt -lt $max_attempts ]; do
        if docker exec "${POSTGRES_CONTAINER_NAME}" pg_isready -U "${POSTGRES_USER}" > /dev/null 2>&1; then
            log "PostgreSQL is ready!"

            return
        fi
        
        attempt=$((attempt + 1))
        log "Waiting for PostgreSQL... (attempt $attempt/$max_attempts)"
        sleep 2
    done
    
    log "ERROR: PostgreSQL failed to start within expected time"
    docker logs "${POSTGRES_CONTAINER_NAME}" 2>&1 | tail -20
    exit 1
}

download_sui_binary() {
    log "Downloading Sui binary version..."
    
    brew install sui
}

start_sui_network() {
    log "Starting local Sui network..."
    log "Configuration:"
    log "  - Epoch duration: ${EPOCH_DURATION_MS}ms"
    log "  - PostgreSQL port: ${POSTGRES_PORT}"
    log "  - Database name: ${POSTGRES_DB}"
    
    "${SUI_BINARY_PATH}" start \
        --force-regenesis \
        --with-faucet \
        --with-indexer \
        --with-graphql \
        --pg-port "${POSTGRES_PORT}" \
        --pg-db-name "${POSTGRES_DB}" \
        --epoch-duration-ms "${EPOCH_DURATION_MS}" &
    
    local sui_pid=$!
    log "Sui network started with PID ${sui_pid}"
    
    log "Waiting for network to initialize..."
    local wait_time=$((EPOCH_DURATION_MS / 1000 + 10))
    sleep "${wait_time}"
    
    if ! kill -0 $sui_pid 2>/dev/null; then
        log "ERROR: Sui network process died unexpectedly"
        exit 1
    fi
    
    log "Sui network is running and ready for use"
    log "GraphQL endpoint: http://localhost:9125/graphql"
    log "Faucet endpoint: http://localhost:9123"
    log "JSON-RPC endpoint: http://localhost:9000"
}

wait_for_network() {
    log "Network setup complete. Press Ctrl+C to stop all services."
    
    while true; do
        if ! pgrep -f "sui start" > /dev/null 2>&1; then
            log "Sui network process stopped unexpectedly"
            exit 1
        fi
        
        if ! container_running; then
            log "PostgreSQL container stopped unexpectedly"
            exit 1
        fi
        
        sleep 5
    done
}

check_prerequisites() {
    local missing_deps=()
    
    command -v docker >/dev/null 2>&1 || missing_deps+=("docker")
    command -v wget >/dev/null 2>&1 || missing_deps+=("wget")
    command -v tar >/dev/null 2>&1 || missing_deps+=("tar")
    
    if [[ ${#missing_deps[@]} -gt 0 ]]; then
        log "ERROR: Missing required dependencies: ${missing_deps[*]}"
        log "Please install the missing dependencies and try again"
        exit 1
    fi
    
    if ! docker info >/dev/null 2>&1; then
        log "ERROR: Docker daemon is not running or not accessible"
        log "Please start Docker and ensure you have permission to use it"
        exit 1
    fi
}

main() {
    log "Setting up Sui local network with PostgreSQL indexer"
    
    check_prerequisites
    setup_postgres
    download_sui_binary
    start_sui_network
    wait_for_network
}

if [[ "${BASH_SOURCE[0]}" == "${0}" ]]; then
    main "$@"
fi