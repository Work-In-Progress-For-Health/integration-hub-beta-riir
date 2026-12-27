#!/usr/bin/env bash
# Disposable Service Bus for the SOAP smoke check (spec/08 §8.5, spec/18 §2).
# Run from the repository root. No production credentials or existing queues.
set -euo pipefail
image=$1
network=$2
port=$3
work=$4
svc="ihb-soap-$$"
broker="$svc-broker"
sql="$svc-sql"
created=()
cleanup() {
    for container in "${created[@]}"; do
        podman rm -f "$container" >/dev/null || true
    done
}
trap cleanup EXIT
# Reuse the reviewed pins from Compose. Do not join the developer's stack.
pinned_image() {
    awk -v service="$1:" '$1 == service {found=1} found && $1=="image:" {gsub(/"/,"",$2); print $2; exit}' local/docker-compose.yml
}
sql_image=$(pinned_image sqledge)
broker_image=$(pinned_image sb-emulator)
[[ $sql_image == mcr.microsoft.com/*@sha256:* && $broker_image == mcr.microsoft.com/*@sha256:* ]]
export MSSQL_SA_PASSWORD="Tmp-$(openssl rand -hex 16)!"
podman run -d --name "$sql" --network "$network" --network-alias sqledge \
    -e ACCEPT_EULA=Y -e MSSQL_SA_PASSWORD "$sql_image"
created=("$sql")
podman run -d --name "$broker" --network "$network" --network-alias sb-emulator \
    -p 127.0.0.1:5672:5672 -e ACCEPT_EULA=Y -e MSSQL_SA_PASSWORD -e SQL_SERVER=sqledge \
    -v "$PWD/local/ServiceBusEmulatorConfig.json:/ServiceBus_Emulator/ConfigFiles/Config.json:ro,z" "$broker_image"
created=("$broker" "$sql")
until podman logs "$broker" 2>&1 | grep -F 'Emulator Service is Successfully Up' >/dev/null; do
    if (( SECONDS > 300 )); then echo "Service Bus emulator did not become ready" >&2; exit 1; fi
    sleep 2
done
podman run -d --name "$svc" --network "$network" --pull=never --read-only \
    --tmpfs /tmp:rw,noexec,nosuid,size=64m --cap-drop=ALL --security-opt=no-new-privileges \
    --user 5678:5678 --cpus=1.0 --memory=256m --pids-limit=128 -p "127.0.0.1:$port:8080" \
    -e PORT=8080 -e HEALTH_CHECK_PORT=9000 -e WORKFLOW_ID=smoke -e MICROSERVICE_ID=soap \
    -e HEALTH_BOARD=TEST -e PEER_SERVICE=TEST -e EGRESS_QUEUE_NAME=local-inthub-phw-transformer-ingress \
    -e EGRESS_SESSION_ID=soap-smoke -e MESSAGE_STORE_QUEUE_NAME=unused -e MESSAGE_STORE_ENABLED=false \
    -e 'SERVICE_BUS_CONNECTION_STRING=Endpoint=sb://sb-emulator;SharedAccessKeyName=RootManageSharedAccessKey;SharedAccessKey=SAS_KEY_VALUE;UseDevelopmentEmulator=true;' \
    -v "$work/server.pem:/run/secrets/cert.pem:ro" -v "$work/server.key:/run/secrets/key.pem:ro" \
    -e TLS_CERT_FILE=/run/secrets/cert.pem -e TLS_KEY_FILE=/run/secrets/key.pem "$image"
created=("$svc" "$broker" "$sql")
deadline=$((SECONDS + 75))
until podman exec "$svc" /usr/local/bin/health-probe 9000; do
    if (( SECONDS > deadline )); then echo "SOAP service did not become ready" >&2; exit 1; fi
    sleep 1
done
request=(curl -fsS --max-time 60 --noproxy '*' --cacert "$work/ca.pem" --resolve "ihb-zot-tls:$port:127.0.0.1")
endpoint="https://ihb-zot-tls:$port/soap"
"${request[@]}" "$endpoint?wsdl" | grep -E '<(wsdl:)?definitions' >/dev/null
"${request[@]}" -H 'Content-Type: text/xml' --data-binary @local/sample_messages/lims-to-mpi.sample.xml \
    "$endpoint" | grep -F '<Status>Success</Status>' >/dev/null
cargo run --locked --quiet -p ihb-bus --example verify_soap_forward
podman stop --time 25 "$svc"
[[ $(podman inspect --format '{{.State.ExitCode}}' "$svc") == 0 ]]
