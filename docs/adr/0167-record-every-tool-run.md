# ADR 0167 — Every FFmpeg, FFprobe and mkvmerge run is recorded

## Status

Accepted (2026-12-23).

## Context

Nobody could look up the command that made a file. Workers kept a tool's command and output only
while it ran, and a failure reason held part of the log (#1246). Working out why a result looks
wrong needs the exact command, the tool version and the log, for good results as well as failed
ones.

Commands hold full local paths. ADR 0161 decided where such paths may appear, but only for failure
reasons.

## Decision

1. A worker reports each FFmpeg, FFprobe and mkvmerge process twice: the exact program and
   arguments when it starts it, and the duration, exit code or signal and last 4 KiB of the log when
   it ends. This includes failed runs, scans and the checks a worker makes at startup.
2. The reports travel in the worker's progress stream, ahead of its result. Startup checks have no
   stream, so the worker prints them before its readiness line. The node agent sends the reports to
   the control plane as they arrive, and the control plane stores one row for each run.
3. A job whose output FFmpeg or mkvmerge made cannot complete until the control plane holds a run of
   that job that wrote that output and exited with code 0. It is refused before anything is staged.
   Before it settles a job and before it submits a scan batch, the agent waits until the reports it
   has are stored, for at most the time it allows any request.
4. While the control plane cannot be reached, the agent keeps the reports in memory and tries again.
   The control plane skips a report it already has. It stores a report for an ended lease, marks it
   late, and changes nothing else. A node can report only runs of its own workers and leases.
5. A job that reuses audio made by an earlier job (ADR 0109) lists that job's runs in its result. The
   list is empty when the audio was made before runs were recorded.
6. ADR 0161 also applies to these records, for successful runs too: they may contain local paths and
   are only for the operator. The route that receives reports answers with a count, and no route
   returns a record.
7. `CUDA_VISIBLE_DEVICES` is the only environment variable recorded, because workers receive their
   secret in the environment.

## Consequences

- The worker protocol is version 7. Control plane, node agents and workers are upgraded together,
  after unfinished media work is drained.
- A stopping agent waits up to 5 seconds for its last reports. This is part of the time ADR 0088
  allows for its last call, so it does not lengthen the stop, and a second signal ends it. Reports
  still unsent then are lost. No job completes without the record of the run that made its output,
  so no new file lacks its command.
- A run can have a start and no result: when its job is cancelled, times out or loses its lease, and
  after a crash or power loss.
- A startup check that pipes one tool into another, or that is stopped at its time limit, may have
  no log.
- Some commands read temporary subtitle or cover files that the worker deletes afterwards, so they
  cannot be run again exactly as recorded.
- For a check of a finished output, the row names the job's source file. The output is in the
  arguments.
- A scan runs FFprobe before the file has a version, so its rows get the version when the scan batch
  is published. A report that arrives after that, because the control plane was slow, has the path
  and no version.
- Rows are kept until someone deletes them. A scan adds at least one row for each file it probes.
- Backup jobs copy files without these tools and have no rows.

## Considered & rejected

- **Return the commands in the job's result.** judgment: a job that crashes or fails returns no
  result, and those are the runs most worth reading.
- **Write a log file beside each output.** judgment: scans and failed jobs have no output, and the
  records would be spread over the nodes.
- **Accept a completion without a record and mark it.** judgment: the user must be able to look up
  the command behind every changed file, and a completion needs the same connection as the report.
- **Remove paths from the stored command.** judgment: the command could then not be run again.
