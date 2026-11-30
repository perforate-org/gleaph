// Offline test of the client-side mutation session tracker (no Router, no dependencies).
import assert from "node:assert/strict";
import { MutationSessionTracker, formatMutationRequest } from "../src/session.ts";

let opened = 0;
const tracker = new MutationSessionTracker(async () => {
  opened += 1;
  return 41n + BigInt(opened);
});

// Concurrent first requests share one lazily opened session and take consecutive seqs.
const [first, second, third] = await Promise.all([tracker.next(), tracker.next(), tracker.next()]);
assert.equal(opened, 1, "the session opens once");
assert.deepEqual(
  [first, second, third].map((request) => [request.session, request.seq]),
  [
    [42n, 0n],
    [42n, 1n],
    [42n, 2n],
  ],
);
// Nothing has an outcome yet: every request acknowledges nothing past seq 0.
assert.equal(tracker.stamp(third).ack_below, 0n);

// Outcomes arrive out of order: the mark moves only past a settled prefix.
tracker.settle(second);
assert.equal(tracker.stamp(third).ack_below, 0n, "seq 0 still outstanding");
tracker.settle(first);
assert.equal(tracker.stamp(third).ack_below, 2n, "0 and 1 settled");
const fourth = await tracker.next();
assert.equal(fourth.seq, 3n);
assert.equal(fourth.ack_below, 2n);
tracker.release(third);
tracker.settle(fourth);
assert.deepEqual(tracker.outstanding, []);
const fifth = await tracker.next();
assert.equal(fifth.ack_below, 4n, "an empty outstanding set acknowledges up to the request");

// A retry of an earlier session's request goes out unchanged.
const old = { session: 7n, seq: 9n, ack_below: 9n };
assert.deepEqual(tracker.stamp(old), old);
assert.equal(formatMutationRequest(old), "7:9");

// After a reset the next request opens a new session from seq 0.
tracker.reset();
const fresh = await tracker.next();
assert.equal(opened, 2);
assert.deepEqual([fresh.session, fresh.seq, fresh.ack_below], [43n, 0n, 0n]);

// A failed open is not cached.
let fail = true;
const flaky = new MutationSessionTracker(async () => {
  if (fail) throw new Error("offline");
  return 5n;
});
await assert.rejects(flaky.next(), /offline/);
fail = false;
assert.equal((await flaky.next()).session, 5n);

console.log("sdk/js session: mutation session tracker passed");
