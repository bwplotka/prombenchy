#!/bin/bash
set -efo pipefail
export SHELLOPTS

IFS=$'\t\n'
source ../.bingo/variables.env

CLUSTER_NAME=$1
if [ -z "${CLUSTER_NAME}" ]; then
    echo "cluster name is required as the first parameter!"
    exit 1
fi

ZONE="${ZONE:-us-central1-a}"
PROJECT_ID="${PROJECT_ID:-$(gcloud config get project)}"

if gcloud container clusters list --project="${PROJECT_ID}" --filter="name=${CLUSTER_NAME}" 2>&1 | grep -q "^${CLUSTER_NAME} "; then
  echo "WARN: Cluster ${CLUSTER_NAME} already exists, skipping creation"
  gcloud container clusters get-credentials "${CLUSTER_NAME}" --zone "${ZONE}" --project "${PROJECT_ID}"
else
  # Disable GKE's built-in node logging DaemonSet (--logging=NONE) so system
  # fluentbit-gke does not compete for CPU/disk or double-ingest benchmark logs.
  gcloud container clusters create "${CLUSTER_NAME}" \
    --project="${PROJECT_ID}" \
    --location="${ZONE}" \
    --workload-pool="${PROJECT_ID}.svc.id.goog" \
    --release-channel=rapid \
    --num-nodes=1 \
    --node-labels="role=core" \
    --machine-type="n2-standard-4" \
    --disk-size=300 \
    --logging=NONE \
    --no-enable-managed-prometheus \
    --quiet
fi

kubectl cluster-info

TEMP_DIR=$(mktemp -d -p "../manifests")
if [ ! -e "${TEMP_DIR}" ]; then
    >&2 echo "Failed to create temp directory"
    exit 1
fi
trap "exit 1" HUP INT PIPE QUIT TERM
trap 'rm -r "${TEMP_DIR}"' EXIT

SA="gmp-prombench"
if ! gcloud iam service-accounts list --project="${PROJECT_ID}" | grep -q "${SA}"; then
  gcloud iam service-accounts create "${SA}" --project="${PROJECT_ID}" \
    --description="A service account used for prombenchy collectors" \
    --display-name="GMP Prombenchy Service Account" \
    --quiet
fi

for ROLE in \
  roles/iam.serviceAccountUser \
  roles/monitoring.metricWriter \
  roles/logging.logWriter \
  roles/telemetry.logsWriter; do
  gcloud projects add-iam-policy-binding "${PROJECT_ID}" \
    --member="serviceAccount:${SA}@${PROJECT_ID}.iam.gserviceaccount.com" \
    --role="${ROLE}" \
    --condition=None \
    --quiet >/dev/null
done

echo "## Installing core monitoring resources (Prometheus, Parca, kube-state-metrics)"
PROJECT_ID="${PROJECT_ID}" "${GOMPLATE}" --input-dir=../manifests/core --output-dir="${TEMP_DIR}"
kubectl apply -f "${TEMP_DIR}"
