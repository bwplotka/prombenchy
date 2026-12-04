#!/bin/bash
set -efo pipefail
export SHELLOPTS

IFS=$'\t\n'

CLUSTER_NAME=$1
if [ -z "${CLUSTER_NAME}" ]; then
    echo "cluster name is required as the first parameter!"
    exit 1
fi

ZONE="${ZONE:-us-central1-a}"
PROJECT_ID="${PROJECT_ID:-$(gcloud config get project)}"

gcloud container clusters delete "${CLUSTER_NAME}" --project="${PROJECT_ID}" --zone "${ZONE}" --quiet
