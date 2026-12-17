#!/bin/bash
set -efo pipefail
export SHELLOPTS

IFS=$'\t\n'

source ../.bingo/variables.env

function kubectlExpandDelete() {
    local DIR=$1
    find "${DIR}" -type f -name "*.yaml" -print0 | sort -z | xargs -0 -n1 cat | "${GOMPLATE}" | kubectl delete --ignore-not-found=true -f -
}

ZONE="${ZONE:-us-central1-a}"
export PROJECT_ID="${PROJECT_ID:-$(gcloud config get project)}"
export LOGGEN_RATE_MBPS="${LOGGEN_RATE_MBPS:-5}"
export FLUSH_INTERVAL_SEC="${FLUSH_INTERVAL_SEC:-1}"

BENCH_NAME=$1
if [ -z "${BENCH_NAME}" ]; then
    echo "benchmark name is required as the first parameter!"
    exit 1
fi
SCENARIO=$2
if [ -z "${SCENARIO}" ]; then
    echo "scenario dir is required as the second parameter!"
    exit 1
fi
CLUSTER_NAME=$3
if [ -z "${CLUSTER_NAME}" ]; then
    echo "cluster name is required as the third parameter!"
    exit 1
fi

echo "## Assuming ${CLUSTER_NAME}"
gcloud container clusters get-credentials "${CLUSTER_NAME}" --zone "${ZONE}" --project "${PROJECT_ID}"

export BENCH_NAME
export ZONE
export CLUSTER_NAME

kubectlExpandDelete "${SCENARIO}"
kubectlExpandDelete "./manifests/load/loggen.yaml"

gcloud container node-pools delete --async --quiet --project="${PROJECT_ID}" --cluster "${CLUSTER_NAME}" --zone "${ZONE}" "${BENCH_NAME}-work-pool"
