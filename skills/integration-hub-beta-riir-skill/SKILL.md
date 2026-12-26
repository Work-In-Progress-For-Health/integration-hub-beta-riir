---
name: integration-hub-beta-riir-skill
description: Use when running, trying out or debugging the Rust Integration Hub Beta locally — bringing up a flow with Podman Compose, sending a test HL7/XML message, previewing what one transformer or server does to a message, or browsing Service Bus queues. Not for changing the code; see integration-hub-beta-riir-maintainer-skill.
---

# Using Integration Hub Beta (Rust)

A Rust rewrite of the NHS Wales Integration Hub. It receives HL7 v2 (and
some XML/FHIR) clinical messages from hospital systems, validates and
transforms them, and delivers them to the Master Patient Index and other
destinations over Azure Service Bus. The Python it replaces is what runs in
production; this runs locally against emulators.

**Synthetic data only.** Never paste a real patient's message into any of
these tools, a log, an issue or a chat. The samples in
`local/sample_messages/` are synthetic.

## Preview one component, no infrastructure

`integration-hub-tester` runs one message through one component's real
library code (a transformer, server or sender) with no Service Bus:

```sh
cargo run -p integration-hub-tester -- list                 # the plugins
cargo run -p integration-hub-tester -- samples <plugin>     # its samples
cargo run -p integration-hub-tester -- run <plugin> --sample <NAME>
cargo run -p integration-hub-tester -- run <plugin> --file msg.hl7
```

Exit status: 0 accepted, 1 rejected or could not run, 2 usage error.

## Run a whole flow

Podman, not Docker, and `podman-compose` by name (`spec/18` §5.0.6). One Compose profile at a time: the Service Bus emulator
has a hard connection quota, and several profiles together exhaust it with
an error that does not say so.

```sh
podman-compose -f local/docker-compose.yml --profile phw-to-mpi up -d
```

Profiles include `phw-to-mpi`, `pims-to-mpi`, `pms-to-mpi`,
`chemo-to-mpi`, `paris-to-mpi`, `mosaiq-to-mpi`, `risp-to-mpi`,
`lims-to-mpi`, `lims-to-wrrs`, `lims-to-trrr` (and `-update`, `-merge`,
`-mllp`), `cav-pms-to-wrrs`, `cav-pms-to-wcrs`, `cav-pms-to-trrr`,
`risp-to-wrrs`,
`wpas-to-proms`, `mpi-to-topic`, `replay`, `dashboard`, `lookup`.
Read `local/docker-compose.yml` for the current list.

- **A cold three-hop flow takes about four minutes**: each hop waits out a
  receive window on an idle queue. Slow is not broken.
- **`compose up` reuses a built image.** After changing code, rebuild:
  `podman build --format oci -f Containerfile --build-arg BIN=<bin> -t ihb-rs/<bin>:dev .`
- On macOS the Podman VM shares only `$HOME`; bind mounts from `/tmp` fail.

## Send test messages

`ultra7` sends synthetic HL7/XML/JSON over MLLP, REST or SOAP, optionally
repeating with one field changing:

```sh
cargo run -p ultra7 -- projects
cargo run -p ultra7 -- send <PROJECT> --repeat 10 --delay-ms 200
cargo run -p ultra7 -- detect local/sample_messages/phw-to-mpi.sample.hl7
```

## Look at the queues

`buswatch` browses queues and messages on the emulator (peek only). The
dashboard (`--profile dashboard`) shows flow health and alarms.

## When something looks wrong

1. Is the message valid for its flow? Preview it with
   `integration-hub-tester` first.
2. Is the right profile up, and only one? `podman ps`.
3. Was the image rebuilt after the change?
4. Is it just slow? Wait out the receive windows.

## Where to read more

- `README.md` — quick start and the gate
- `spec/index.md` — the specification, the source of truth
- `spec/01-architecture.md` — the services and flows
- `spec/02-configuration.md` — every environment variable
