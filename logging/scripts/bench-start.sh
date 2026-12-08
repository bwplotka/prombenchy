#!/bin/bash
set -efo pipefail
export SHELLOPTS

IFS=$'\t\n'

source ../.bingo/variables.env

function kubectlExpandApply() {
    local DIR=$1
    find "${DIR}" -type f -name "*.yaml" -print0 | sort -z | xargs -0 -n1 cat | "${GOMPLATE}" | kubectl apply -f -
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

if gcloud container node-pools list --cluster="${CLUSTER_NAME}" --zone="${ZONE}" --project="${PROJECT_ID}" 2>&1 | grep -q "^${BENCH_NAME}-work-pool "; then
  echo "WARN: node pool ${BENCH_NAME}-work-pool already exists, skipping creation"
else
  echo "## Creating node pool ${BENCH_NAME}-work-pool"
  gcloud container node-pools create "${BENCH_NAME}-work-pool" \
    --project="${PROJECT_ID}" \
    --location="${ZONE}" \
    --cluster="${CLUSTER_NAME}" \
    --max-pods-per-node=200 \
    --machine-type=n2-highmem-8 \
    --disk-size=200 \
    --labels="role=${BENCH_NAME}-work" \
    --node-labels="role=${BENCH_NAME}-work" \
    --num-nodes=1
fi

gcloud iam service-accounts add-iam-policy-binding \
  --project="${PROJECT_ID}" \
  --role roles/iam.workloadIdentityUser \
  --member "serviceAccount:${PROJECT_ID}.svc.id.goog[${BENCH_NAME}/collector]" \
  "gmp-prombench@${PROJECT_ID}.iam.gserviceaccount.com" \
  --quiet

echo "## Applying logging load generator and scenario resources"

export BENCH_NAME
export ZONE
export CLUSTER_NAME

kubectlExpandApply "./manifests/load/loggen.yaml"
kubectlExpandApply "${SCENARIO}"
