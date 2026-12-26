> 来源 `T/A/formal/fix-control/formal-unit-readout.txt`，原件第 1–14 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# formal-unit-readout.txt

```text
T/A/formal/accept/evidence/r1-formal-default/package.log:315:test platform::default_executor::tests::active_work_drains_after_close_and_other_runtimes_own_independent_slots ... ok
T/A/formal/accept/evidence/r1-formal-default/package.log:316:test platform::default_executor::tests::dropping_a_waiter_keeps_a_running_worker_and_skips_cancelled_queue_entries ... ok
T/A/formal/accept/evidence/r1-formal-default/package.log:324:test platform::gzip::tests::cancelled_request_keeps_its_permit_until_running_compression_returns ... ok
T/A/formal/accept/evidence/r1-formal-default/package.log:326:test platform::gzip::tests::first_gzip_job_failure_returns_500_and_a_later_failure_ends_the_body ... ok
T/A/formal/accept/evidence/r1-formal-default/package.log:327:test platform::gzip::tests::gzip_waiters_keep_negotiation_and_stream_encoding ... ok
T/A/formal/accept/evidence/r1-formal-default/package.log:332:test platform::gzip::tests::tcp_gzip_awaits_its_first_frame_and_progresses_with_shared_pool_occupied ... ok
T/A/formal/accept/evidence/r1-formal-default/package.log:1376:test result: ok. 1222 passed; 0 failed; 5 ignored; 0 measured; 0 filtered out; finished in 87.89s
T/A/formal/accept/evidence/r1-formal-coverage/unit-lib/stdout.log:241:test platform::default_executor::tests::active_work_drains_after_close_and_other_runtimes_own_independent_slots ... ok
T/A/formal/accept/evidence/r1-formal-coverage/unit-lib/stdout.log:242:test platform::default_executor::tests::dropping_a_waiter_keeps_a_running_worker_and_skips_cancelled_queue_entries ... ok
T/A/formal/accept/evidence/r1-formal-coverage/unit-lib/stdout.log:250:test platform::gzip::tests::cancelled_request_keeps_its_permit_until_running_compression_returns ... ok
T/A/formal/accept/evidence/r1-formal-coverage/unit-lib/stdout.log:251:test platform::gzip::tests::first_gzip_job_failure_returns_500_and_a_later_failure_ends_the_body ... ok
T/A/formal/accept/evidence/r1-formal-coverage/unit-lib/stdout.log:252:test platform::gzip::tests::gzip_waiters_keep_negotiation_and_stream_encoding ... ok
T/A/formal/accept/evidence/r1-formal-coverage/unit-lib/stdout.log:259:test platform::gzip::tests::tcp_gzip_awaits_its_first_frame_and_progresses_with_shared_pool_occupied ... ok
T/A/formal/accept/evidence/r1-formal-coverage/unit-lib/stdout.log:1295:test result: FAILED. 1221 passed; 1 failed; 5 ignored; 0 measured; 0 filtered out; finished in 112.68s
```
