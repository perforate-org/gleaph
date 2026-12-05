import type {
  ApiMutationRequest,
  ApiPlanResponse,
  ApiPrepareRequest,
  ApiPrepareResponse,
  ApiPreparedQueryRequest,
  ApiQueryRequest,
  GqlMutationResult,
  GqlQueryResult,
  ApiPreparedMutationRequest,
  ApiValue,
  Answer,
  Interpretation,
  MutationStatus,
  PreparedManifest,
  PreparedSortSpec,
  ReadMode,
} from "./types.ts";
import type {
  BulkLoadCommand,
  BulkLoadJobId,
  BulkLoadResponse,
  BulkLoadStatusPage,
  BulkLoadStatusRequest,
} from "./bulk.ts";
import {
  makeAtomicInsertRequest,
  type AtomicInsertRequest,
  type AtomicInsertRequestInput,
  type AtomicInsertResponse,
} from "./atomic.ts";
import { GleaphCanisterError } from "./errors.ts";
import {
  GleaphMutationOutcomeUnknownError,
  MutationSessionTracker,
  type MutationRequest,
  type MutationRequestId,
} from "./session.ts";
import { makePreparedMutationRequest, makePreparedQueryRequest } from "./values.ts";

/** A mutation as the transport sends it: under a definite session request. */
export type SessionMutation<T> = T & { request: MutationRequest };

/** What the Router returns for an atomic insert, before the client adds the request. */
export type AtomicInsertOutcome = Omit<AtomicInsertResponse, "request">;

/** `atomicInsert` input: the request is optional (omitted → the session's next one). */
export type AtomicInsertInput = Omit<AtomicInsertRequestInput, "request"> & {
  request?: MutationRequest;
};

/** A started durable bulk-load job. */
export interface StartedBulkLoad {
  /** The job: the Start request's `(session, seq)`. Append/Finalize/Abort/status name it. */
  job: BulkLoadJobId;
  next_chunk_index: number;
  request: MutationRequest;
}

export interface GleaphTransport {
  explain(request: ApiQueryRequest): Promise<ApiPlanResponse>;
  interpret(graphName: string, text: string): Promise<Interpretation>;
  ask(graphName: string, text: string, readMode?: ReadMode): Promise<Answer>;
  gqlQuery(request: ApiQueryRequest): Promise<GqlQueryResult>;
  /** Open a Router mutation session for the caller (`open_mutation_session`). */
  openMutationSession(): Promise<bigint>;
  gqlMutate(request: SessionMutation<ApiMutationRequest>): Promise<GqlQueryResult>;
  /** One SQL statement (`sql_query`, ADR 0145): `query` holds SQL, `$1`… params are named "1"…. */
  sqlQuery(request: ApiQueryRequest): Promise<GqlQueryResult>;
  /** One openCypher query (`cypher_query`, ADR 0151): `query` holds Cypher; `$name` params bind as in GQL. */
  cypherQuery(request: ApiQueryRequest): Promise<GqlQueryResult>;
  /** One idempotent SQL `INSERT`/`UPDATE`/`DELETE` (`sql_mutate`, ADR 0145). */
  sqlMutate(request: SessionMutation<ApiMutationRequest>): Promise<GqlQueryResult>;
  /** One idempotent openCypher write: `CREATE`/`SET`/`REMOVE`/`DELETE` (`cypher_mutate`, ADR 0151). */
  cypherMutate(request: SessionMutation<ApiMutationRequest>): Promise<GqlQueryResult>;
  prepare(request: ApiPrepareRequest): Promise<ApiPrepareResponse>;
  listPrepared(graphName: string): Promise<PreparedManifest>;
  preparedQuery(request: ApiPreparedQueryRequest): Promise<GqlQueryResult>;
  preparedMutate(request: SessionMutation<ApiPreparedMutationRequest>): Promise<GqlQueryResult>;
  mutationStatus(graphName: string | null, request: MutationRequestId): Promise<MutationStatus>;
  atomicInsert(request: AtomicInsertRequest): Promise<AtomicInsertOutcome>;
  atomicInsertStatus(
    graphName: string | null,
    request: MutationRequestId,
  ): Promise<AtomicInsertOutcome>;
  bulkLoad(command: BulkLoadCommand): Promise<BulkLoadResponse>;
  bulkLoadStatus(request: BulkLoadStatusRequest): Promise<BulkLoadStatusPage>;
  dropPrepared(name: string): Promise<boolean>;
}

/**
 * Router client. Idempotent mutations (`gqlMutate`, `preparedMutate`, `atomicInsert`, bulk-load
 * Start) run under requests of one Router mutation session per client: the client opens it on
 * first use, numbers requests from 0, and reports with every request the sequence number below
 * which it has every outcome (`ack_below`). Each mutation returns the request it ran under; when
 * its outcome is lost the call throws `GleaphMutationOutcomeUnknownError` carrying the request,
 * and passing that request back retries it (the Router replays instead of running it twice).
 */
export interface GleaphClient {
  /** Allocate the next request of the client's mutation session (opening it on first use). */
  mutationRequest(): Promise<MutationRequest>;
  /** Give up on a request whose outcome never arrived; it will not be retried. Outstanding
   * requests hold the session's acknowledgement mark back. */
  releaseMutationRequest(request: MutationRequestId): void;
  /** Drop the session: the next mutation opens a new one (e.g. after its lease ran out). */
  resetMutationSession(): void;
  mutationStatus(graphName: string | null, request: MutationRequestId): Promise<MutationStatus>;
  atomicInsert(input: AtomicInsertInput): Promise<AtomicInsertResponse>;
  atomicInsertStatus(
    graphName: string | null,
    request: MutationRequestId,
  ): Promise<AtomicInsertResponse>;
  /** Start a durable bulk-load job; omit `request` for a new job, pass it to retry the Start. */
  startBulkLoad(graphName?: string, request?: MutationRequest): Promise<StartedBulkLoad>;
  explain(request: ApiQueryRequest): Promise<ApiPlanResponse>;
  interpret(graphName: string, text: string): Promise<Interpretation>;
  ask(graphName: string, text: string, readMode?: ReadMode): Promise<Answer>;
  gqlQuery(request: ApiQueryRequest): Promise<GqlQueryResult>;
  gqlMutate(request: ApiMutationRequest): Promise<GqlQueryResult & { request: MutationRequest }>;
  /** Run one SQL statement; the Router lowers it to GQL and serves it as `gqlQuery` (ADR 0145). */
  sqlQuery(request: ApiQueryRequest): Promise<GqlQueryResult>;
  /** Run one openCypher query; the Router reads it into GQL and serves it as `gqlQuery` (ADR 0151). */
  cypherQuery(request: ApiQueryRequest): Promise<GqlQueryResult>;
  /** Run one idempotent SQL `INSERT`/`UPDATE`/`DELETE` as `gqlMutate` runs GQL (ADR 0145). */
  sqlMutate(request: ApiMutationRequest): Promise<GqlQueryResult & { request: MutationRequest }>;
  /** Run one idempotent openCypher write as `gqlMutate` runs GQL (ADR 0151). */
  cypherMutate(request: ApiMutationRequest): Promise<GqlQueryResult & { request: MutationRequest }>;
  prepare(request: ApiPrepareRequest): Promise<ApiPrepareResponse>;
  listPrepared(graphName: string): Promise<PreparedManifest>;
  preparedQuery(request: ApiPreparedQueryRequest): Promise<GqlQueryResult>;
  preparedQuery(
    name: string,
    params?: Record<string, unknown | ApiValue>,
    sort?: PreparedSortSpec[],
  ): Promise<GqlQueryResult>;
  preparedMutate(request: ApiPreparedMutationRequest): Promise<GqlMutationResult>;
  preparedMutate(
    name: string,
    params?: Record<string, unknown | ApiValue>,
    request?: MutationRequest,
    sort?: PreparedSortSpec[],
  ): Promise<GqlMutationResult>;
  /** Send one bulk-load command. A Start's request gets the session's acknowledgement mark. */
  bulkLoad(command: BulkLoadCommand): Promise<BulkLoadResponse>;
  bulkLoadStatus(request: BulkLoadStatusRequest): Promise<BulkLoadStatusPage>;
  dropPrepared(name: string): Promise<boolean>;
}

/** A Router rejection the caller may retry under the same request (nothing ran). */
function isTransientRouterError(error: GleaphCanisterError): boolean {
  const cause = error.causeValue as { Err?: Record<string, unknown> } | undefined;
  return cause?.Err !== undefined && "Busy" in cause.Err;
}

class TransportBackedGleaphClient implements GleaphClient {
  readonly #sessions: MutationSessionTracker;

  constructor(private readonly transport: GleaphTransport) {
    this.#sessions = new MutationSessionTracker(() => transport.openMutationSession());
  }

  /** Send one mutation under `request` (or the session's next), settling it once its outcome
   * arrives. */
  async #send<T>(
    request: MutationRequest | undefined,
    call: (request: MutationRequest) => Promise<T>,
  ): Promise<{ result: T; request: MutationRequest }> {
    const stamped = this.#sessions.stamp(request ?? (await this.#sessions.next()));
    let result: T;
    try {
      result = await call(stamped);
    } catch (error) {
      if (error instanceof GleaphCanisterError) {
        if (!isTransientRouterError(error)) this.#sessions.settle(stamped);
        throw error;
      }
      throw new GleaphMutationOutcomeUnknownError(stamped, error);
    }
    this.#sessions.settle(stamped);
    return { result, request: stamped };
  }

  mutationRequest(): Promise<MutationRequest> {
    return this.#sessions.next();
  }

  releaseMutationRequest(request: MutationRequestId): void {
    this.#sessions.release(request);
  }

  resetMutationSession(): void {
    this.#sessions.reset();
  }

  explain(request: ApiQueryRequest): Promise<ApiPlanResponse> {
    return this.transport.explain(request);
  }

  interpret(graphName: string, text: string): Promise<Interpretation> {
    return this.transport.interpret(graphName, text);
  }

  ask(graphName: string, text: string, readMode?: ReadMode): Promise<Answer> {
    return this.transport.ask(graphName, text, readMode);
  }

  gqlQuery(request: ApiQueryRequest): Promise<GqlQueryResult> {
    return this.transport.gqlQuery(request);
  }

  async gqlMutate(
    request: ApiMutationRequest,
  ): Promise<GqlQueryResult & { request: MutationRequest }> {
    const sent = await this.#send(request.request, (stamped) =>
      this.transport.gqlMutate({ ...request, request: stamped }),
    );
    return { ...sent.result, request: sent.request };
  }

  sqlQuery(request: ApiQueryRequest): Promise<GqlQueryResult> {
    return this.transport.sqlQuery(request);
  }

  cypherQuery(request: ApiQueryRequest): Promise<GqlQueryResult> {
    return this.transport.cypherQuery(request);
  }

  async sqlMutate(
    request: ApiMutationRequest,
  ): Promise<GqlQueryResult & { request: MutationRequest }> {
    const sent = await this.#send(request.request, (stamped) =>
      this.transport.sqlMutate({ ...request, request: stamped }),
    );
    return { ...sent.result, request: sent.request };
  }

  async cypherMutate(
    request: ApiMutationRequest,
  ): Promise<GqlQueryResult & { request: MutationRequest }> {
    const sent = await this.#send(request.request, (stamped) =>
      this.transport.cypherMutate({ ...request, request: stamped }),
    );
    return { ...sent.result, request: sent.request };
  }

  prepare(request: ApiPrepareRequest): Promise<ApiPrepareResponse> {
    return this.transport.prepare(request);
  }

  listPrepared(graphName: string): Promise<PreparedManifest> {
    return this.transport.listPrepared(graphName);
  }

  preparedQuery(
    requestOrName: ApiPreparedQueryRequest | string,
    params?: Record<string, unknown | ApiValue>,
    sort?: PreparedSortSpec[],
  ): Promise<GqlQueryResult> {
    const request =
      typeof requestOrName === "string"
        ? makePreparedQueryRequest(requestOrName, params, sort)
        : requestOrName;
    return this.transport.preparedQuery(request);
  }

  preparedMutate(request: ApiPreparedMutationRequest): Promise<GqlMutationResult>;
  preparedMutate(
    name: string,
    params?: Record<string, unknown | ApiValue>,
    request?: MutationRequest,
    sort?: PreparedSortSpec[],
  ): Promise<GqlMutationResult>;
  async preparedMutate(
    requestOrName: ApiPreparedMutationRequest | string,
    params?: Record<string, unknown | ApiValue>,
    request?: MutationRequest,
    sort?: PreparedSortSpec[],
  ): Promise<GqlMutationResult> {
    const prepared: ApiPreparedMutationRequest =
      typeof requestOrName === "string"
        ? makePreparedMutationRequest(requestOrName, params, request, sort)
        : requestOrName;
    const sent = await this.#send(prepared.request, (stamped) =>
      this.transport.preparedMutate({ ...prepared, request: stamped }),
    );
    return { ...sent.result, request: sent.request };
  }

  mutationStatus(graphName: string | null, request: MutationRequestId): Promise<MutationStatus> {
    return this.transport.mutationStatus(graphName, request);
  }

  async atomicInsert(input: AtomicInsertInput): Promise<AtomicInsertResponse> {
    // Validate before allocating so a malformed batch never holds a request outstanding.
    const probe = { session: 0n, seq: 0n, ack_below: 0n };
    makeAtomicInsertRequest({ ...input, request: input.request ?? probe });
    const sent = await this.#send(input.request, (stamped) =>
      this.transport.atomicInsert(makeAtomicInsertRequest({ ...input, request: stamped })),
    );
    return { ...sent.result, request: sent.request };
  }

  async atomicInsertStatus(
    graphName: string | null,
    request: MutationRequestId,
  ): Promise<AtomicInsertResponse> {
    const outcome = await this.transport.atomicInsertStatus(graphName, request);
    return { ...outcome, request: { ...request, ack_below: request.seq } };
  }

  async startBulkLoad(graphName?: string, request?: MutationRequest): Promise<StartedBulkLoad> {
    const graph_name: [] | [string] = graphName === undefined ? [] : [graphName];
    const sent = await this.#send(request, (stamped) =>
      this.transport.bulkLoad({ Start: { graph_name, request: stamped } }),
    );
    if (!("Started" in sent.result)) {
      throw new GleaphCanisterError("unexpected bulk-load Start response", sent.result);
    }
    return {
      job: { session: sent.request.session, seq: sent.request.seq },
      next_chunk_index: sent.result.Started.next_chunk_index,
      request: sent.request,
    };
  }

  dropPrepared(name: string): Promise<boolean> {
    return this.transport.dropPrepared(name);
  }

  async bulkLoad(command: BulkLoadCommand): Promise<BulkLoadResponse> {
    if (!("Start" in command)) return this.transport.bulkLoad(command);
    const start = command.Start;
    const sent = await this.#send(start.request, (stamped) =>
      this.transport.bulkLoad({ Start: { ...start, request: stamped } }),
    );
    return sent.result;
  }

  bulkLoadStatus(request: BulkLoadStatusRequest): Promise<BulkLoadStatusPage> {
    return this.transport.bulkLoadStatus(request);
  }
}

/**
 * Forwarding base for generated prepared clients.
 *
 * A `GleaphClientWrapper` delegates every operation to an inner `GleaphClient`, so generated
 * code can extend it and add prepared operations while keeping the full dynamic GQL surface on
 * the same value. The generated `withPreparedQueries` helper constructs it; the inner client is
 * never mutated.
 */
export class GleaphClientWrapper implements GleaphClient {
  constructor(protected readonly inner: GleaphClient) {}

  mutationRequest(): Promise<MutationRequest> {
    return this.inner.mutationRequest();
  }

  releaseMutationRequest(request: MutationRequestId): void {
    this.inner.releaseMutationRequest(request);
  }

  resetMutationSession(): void {
    this.inner.resetMutationSession();
  }

  mutationStatus(graphName: string | null, request: MutationRequestId): Promise<MutationStatus> {
    return this.inner.mutationStatus(graphName, request);
  }

  atomicInsert(input: AtomicInsertInput): Promise<AtomicInsertResponse> {
    return this.inner.atomicInsert(input);
  }

  atomicInsertStatus(
    graphName: string | null,
    request: MutationRequestId,
  ): Promise<AtomicInsertResponse> {
    return this.inner.atomicInsertStatus(graphName, request);
  }

  startBulkLoad(graphName?: string, request?: MutationRequest): Promise<StartedBulkLoad> {
    return this.inner.startBulkLoad(graphName, request);
  }

  explain(request: ApiQueryRequest): Promise<ApiPlanResponse> {
    return this.inner.explain(request);
  }

  interpret(graphName: string, text: string): Promise<Interpretation> {
    return this.inner.interpret(graphName, text);
  }

  ask(graphName: string, text: string, readMode?: ReadMode): Promise<Answer> {
    return this.inner.ask(graphName, text, readMode);
  }

  gqlQuery(request: ApiQueryRequest): Promise<GqlQueryResult> {
    return this.inner.gqlQuery(request);
  }

  gqlMutate(request: ApiMutationRequest): Promise<GqlQueryResult & { request: MutationRequest }> {
    return this.inner.gqlMutate(request);
  }

  sqlQuery(request: ApiQueryRequest): Promise<GqlQueryResult> {
    return this.inner.sqlQuery(request);
  }

  cypherQuery(request: ApiQueryRequest): Promise<GqlQueryResult> {
    return this.inner.cypherQuery(request);
  }

  sqlMutate(request: ApiMutationRequest): Promise<GqlQueryResult & { request: MutationRequest }> {
    return this.inner.sqlMutate(request);
  }

  cypherMutate(request: ApiMutationRequest): Promise<GqlQueryResult & { request: MutationRequest }> {
    return this.inner.cypherMutate(request);
  }

  prepare(request: ApiPrepareRequest): Promise<ApiPrepareResponse> {
    return this.inner.prepare(request);
  }

  listPrepared(graphName: string): Promise<PreparedManifest> {
    return this.inner.listPrepared(graphName);
  }

  preparedQuery(request: ApiPreparedQueryRequest): Promise<GqlQueryResult>;
  preparedQuery(
    name: string,
    params?: Record<string, unknown | ApiValue>,
    sort?: PreparedSortSpec[],
  ): Promise<GqlQueryResult>;
  preparedQuery(
    requestOrName: ApiPreparedQueryRequest | string,
    params?: Record<string, unknown | ApiValue>,
    sort?: PreparedSortSpec[],
  ): Promise<GqlQueryResult> {
    if (typeof requestOrName === "string") {
      return this.inner.preparedQuery(requestOrName, params, sort);
    }
    return this.inner.preparedQuery(requestOrName);
  }

  preparedMutate(request: ApiPreparedMutationRequest): Promise<GqlMutationResult>;
  preparedMutate(
    name: string,
    params?: Record<string, unknown | ApiValue>,
    request?: MutationRequest,
    sort?: PreparedSortSpec[],
  ): Promise<GqlMutationResult>;
  preparedMutate(
    requestOrName: ApiPreparedMutationRequest | string,
    params?: Record<string, unknown | ApiValue>,
    request?: MutationRequest,
    sort?: PreparedSortSpec[],
  ): Promise<GqlMutationResult> {
    if (typeof requestOrName !== "string") {
      return this.inner.preparedMutate(requestOrName);
    }
    return this.inner.preparedMutate(requestOrName, params, request, sort);
  }

  bulkLoad(command: BulkLoadCommand): Promise<BulkLoadResponse> {
    return this.inner.bulkLoad(command);
  }

  bulkLoadStatus(request: BulkLoadStatusRequest): Promise<BulkLoadStatusPage> {
    return this.inner.bulkLoadStatus(request);
  }

  dropPrepared(name: string): Promise<boolean> {
    return this.inner.dropPrepared(name);
  }
}

export function createGleaphClientFromTransport(transport: GleaphTransport): GleaphClient {
  return new TransportBackedGleaphClient(transport);
}
