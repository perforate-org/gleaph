import { GleaphSdkError } from "./errors.ts";

/**
 * One idempotent mutation request's place in the caller's Router mutation session (RIFL-style
 * exactly-once RPCs). The client numbers its requests in a session from 0; a retry reuses the
 * same `(session, seq)` and the Router replays the recorded outcome instead of running the
 * mutation again. `ack_below` tells the Router that every request below it has its outcome
 * received and will not be retried; it is at most `seq`.
 */
export interface MutationRequest {
  session: bigint;
  seq: bigint;
  ack_below: bigint;
}

/** A request's identity without its acknowledgement mark: what status queries and bulk-load
 * jobs name. */
export interface MutationRequestId {
  session: bigint;
  seq: bigint;
}

/**
 * The Router refused nothing yet but the call's outcome never arrived (a transport failure,
 * timeout, or undecodable reply). The request stays outstanding: retry it by passing `request`
 * back to the same call, query its status, or give it up with `releaseMutationRequest`.
 */
export class GleaphMutationOutcomeUnknownError extends GleaphSdkError {
  readonly request: MutationRequest;

  constructor(request: MutationRequest, cause: unknown) {
    super(
      `outcome of mutation request ${request.session}:${request.seq} is unknown: ${String(
        cause instanceof Error ? cause.message : cause,
      )}`,
      "GLEAPH_MUTATION_OUTCOME_UNKNOWN",
      cause,
    );
    this.name = "GleaphMutationOutcomeUnknownError";
    this.request = request;
  }
}

/**
 * The client side of one Router mutation session: opens the session lazily, hands out sequence
 * numbers, and tracks which requests still await their outcome so every request it sends
 * acknowledges exactly the settled prefix (`ack_below` = the lowest outstanding seq).
 *
 * A request is outstanding from allocation until `settle` (its outcome arrived, success or a
 * Router rejection) or `release` (the caller gives up retrying it). An outstanding request
 * holds the acknowledgement mark back, and the Router accepts requests only within a window of
 * 4096 past that mark, so release requests you will never retry.
 */
export class MutationSessionTracker {
  #session: bigint | null = null;
  #opening: Promise<bigint> | null = null;
  #nextSeq = 0n;
  readonly #outstanding = new Set<bigint>();

  readonly #open: () => Promise<bigint>;

  constructor(open: () => Promise<bigint>) {
    this.#open = open;
  }

  /** Allocate the next request of the session, opening it on first use. */
  async next(): Promise<MutationRequest> {
    const session = await this.#ensureSession();
    const seq = this.#nextSeq;
    this.#nextSeq += 1n;
    this.#outstanding.add(seq);
    return { session, seq, ack_below: this.#ackBelow(seq) };
  }

  /**
   * The request as it should go on the wire now: a request of this session gets the current
   * acknowledgement mark (never above its own seq); a request of an earlier session (kept
   * across a reset or a restart) is sent unchanged.
   */
  stamp(request: MutationRequestId & Partial<MutationRequest>): MutationRequest {
    if (request.session !== this.#session) {
      return {
        session: request.session,
        seq: request.seq,
        ack_below: request.ack_below ?? request.seq,
      };
    }
    return { session: request.session, seq: request.seq, ack_below: this.#ackBelow(request.seq) };
  }

  /** The request's outcome arrived; it will not be retried. */
  settle(request: MutationRequestId): void {
    if (request.session === this.#session) this.#outstanding.delete(request.seq);
  }

  /** Give up on a request without its outcome; it will not be retried. */
  release(request: MutationRequestId): void {
    this.settle(request);
  }

  /** Forget the session: the next request opens a new one. Requests of the old session can
   * still be retried by passing them explicitly. */
  reset(): void {
    this.#session = null;
    this.#opening = null;
    this.#nextSeq = 0n;
    this.#outstanding.clear();
  }

  /** The current session id, if one is open. */
  get session(): bigint | null {
    return this.#session;
  }

  /** Requests of the current session still awaiting their outcome, ascending. */
  get outstanding(): bigint[] {
    return [...this.#outstanding].sort((left, right) => (left < right ? -1 : left > right ? 1 : 0));
  }

  #ackBelow(seq: bigint): bigint {
    let low = seq;
    for (const pending of this.#outstanding) if (pending < low) low = pending;
    return low;
  }

  async #ensureSession(): Promise<bigint> {
    if (this.#session !== null) return this.#session;
    if (this.#opening === null) {
      const opening = this.#open().then(
        (session) => {
          if (this.#opening === opening) {
            this.#session = session;
            this.#nextSeq = 0n;
            this.#outstanding.clear();
            this.#opening = null;
          }
          return session;
        },
        (error: unknown) => {
          if (this.#opening === opening) this.#opening = null;
          throw error;
        },
      );
      this.#opening = opening;
    }
    return this.#opening;
  }
}

/** Format a request (or bulk-load job) as `SESSION:SEQ`. */
export function formatMutationRequest(request: MutationRequestId): string {
  return `${request.session}:${request.seq}`;
}
