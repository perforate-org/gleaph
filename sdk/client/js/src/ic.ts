import { Actor, HttpAgent, type ActorSubclass, type Identity } from "@icp-sdk/core/agent";
import { IDL } from "@icp-sdk/core/candid";
import { Principal } from "@icp-sdk/core/principal";
import {
  createGleaphClientFromTransport,
  type AtomicInsertOutcome,
  type GleaphClient,
  type GleaphTransport,
  type SessionMutation,
} from "./client.ts";
import type { AtomicInsertReceiptV1, AtomicInsertRequest } from "./atomic.ts";
import type { MutationRequest, MutationRequestId } from "./session.ts";
import { GleaphCanisterError } from "./errors.ts";
import { GqlQueryRows, graphIdlFactory } from "./idl.ts";
import { normalizeManifest, type RawPreparedManifest } from "./manifest.ts";
import type {
  ApiMutationRequest,
  ApiPreparedMutationRequest,
  ApiPlanResponse,
  ApiPrepareRequest,
  ApiPrepareResponse,
  ApiPreparedQueryRequest,
  ApiQueryRequest,
  Answer,
  AskFailure,
  AskParameter,
  AskParameterValue,
  AskStatus,
  DecimalScales,
  GqlQueryResult,
  Interpretation,
  InterpretationStatus,
  MutationStatus,
  PreparedManifest,
  ReadMode,
} from "./types.ts";
import type {
  BulkLoadCommand,
  BulkLoadJobId,
  BulkLoadResponse,
  BulkLoadStatusPage,
  BulkLoadStatusRequest,
} from "./bulk.ts";
import { toApiParams } from "./values.ts";
import { encodeCanonicalGqlValue } from "./canonical-value.ts";

type Result<T> = { Ok: T; Err?: never } | { Ok?: never; Err: Record<string, unknown> };
type ActorInterfaceFactory = Parameters<typeof Actor.createActor>[0];

interface GleaphActorMethods {
  explain(query: string): Promise<Result<ApiPlanResponse>>;
  interpret(graph_name: string, text: string): Promise<Result<RawInterpretation>>;
  ask(graph_name: string, text: string, read_mode: ReadMode): Promise<Result<RawAnswer>>;
  gql_query(
    query: string,
    params: Uint8Array,
    read_mode: ReadMode,
  ): Promise<Result<GqlQueryWireResult>>;
  sql_query(
    sql: string,
    params: Uint8Array,
    read_mode: ReadMode,
  ): Promise<Result<GqlQueryWireResult>>;
  cypher_query(
    cypher: string,
    params: Uint8Array,
    read_mode: ReadMode,
  ): Promise<Result<GqlQueryWireResult>>;
  open_mutation_session(): Promise<Result<bigint>>;
  mutation_status(
    graph_name: [] | [string],
    session: bigint,
    seq: bigint,
  ): Promise<Result<RawMutationStatus>>;
  atomic_insert(request: AtomicInsertRequest): Promise<Result<RawAtomicInsertResponse>>;
  atomic_insert_status(
    graph_name: [] | [string],
    session: bigint,
    seq: bigint,
  ): Promise<Result<RawAtomicInsertResponse>>;
  gql_mutate(
    query: string,
    params: Uint8Array,
    request: MutationRequest,
  ): Promise<Result<GqlQueryWireResult>>;
  sql_mutate(
    sql: string,
    params: Uint8Array,
    request: MutationRequest,
  ): Promise<Result<GqlQueryWireResult>>;
  cypher_mutate(
    cypher: string,
    params: Uint8Array,
    request: MutationRequest,
  ): Promise<Result<GqlQueryWireResult>>;
  prepare(
    name: string,
    query: string,
    options: [] | [ApiPrepareRequest["options"]],
  ): Promise<Result<ApiPrepareResponse>>;
  list_prepared(graphName: string | null): Promise<Result<RawPreparedManifest>>;
  prepared_query(
    name: string,
    params: Uint8Array,
    sort: [] | [{ key: string; direction: string }[]],
    read_mode: ReadMode,
  ): Promise<Result<GqlQueryWireResult>>;
  prepared_mutate(
    name: string,
    params: Uint8Array,
    request: MutationRequest,
  ): Promise<Result<GqlQueryWireResult>>;
  bulk_load(command: BulkLoadCommand): Promise<Result<BulkLoadResponse>>;
  bulk_load_status(
    graphName: [] | [string],
    job: BulkLoadJobId,
    receiptCursor: [] | [number],
    maxReceipts: number,
  ): Promise<Result<BulkLoadStatusPage>>;
  drop_prepared(name: string): Promise<Result<null>>;
}

type WireVariant = Record<string, null>;

type RawMutationStatus = {
  phase: WireVariant;
  last_error: [] | [string];
  next_action: string;
};

type RawAtomicInsertResponse = {
  status: RawMutationStatus;
  receipt: [] | [AtomicInsertReceiptV1];
};

function toMutationStatus(raw: RawMutationStatus): MutationStatus {
  return {
    phase: wireVariantName(raw.phase) as MutationStatus["phase"],
    last_error: raw.last_error[0] ?? null,
    next_action: raw.next_action,
  };
}

function toAtomicInsertOutcome(raw: RawAtomicInsertResponse): AtomicInsertOutcome {
  return { status: toMutationStatus(raw.status), receipt: raw.receipt[0] ?? null };
}

function graphOption(graphName: string | null | undefined): [] | [string] {
  return graphName === null || graphName === undefined ? [] : [graphName];
}

type RawInterpretation = {
  status: WireVariant;
  operation: [] | [string];
  parameters: { name: string; value: Record<string, unknown> }[];
  missing: string[];
};

type WireDecimalScales = [] | [{ column: string; scale: number }[]];

type RawAnswer = {
  status: WireVariant;
  interpretation: RawInterpretation;
  rows:
    | []
    | [{ row_count: bigint; rows_blob: [] | [Uint8Array]; decimal_scales: WireDecimalScales }];
  failure: [] | [{ kind: WireVariant; message: string }];
  candidates: {
    parameter: string;
    requested: string;
    candidates: { canonical: string; label: [] | [string] }[];
  }[];
};

type GqlQueryWireResult = {
  row_count: bigint;
  rows_blob: [] | [Uint8Array];
  phase: [] | [Record<string, null>];
  token:
    | []
    | [{ mutation_id: bigint; shards: { shard_id: number; label_stats_seq: [] | [bigint] }[] }];
  decimal_scales: WireDecimalScales;
};

type GleaphActor = ActorSubclass<GleaphActorMethods>;

function decodeRowsBlob(rowsBlob: [] | [Uint8Array]): Record<string, import("./types").ApiValue>[] {
  if (rowsBlob.length === 0) {
    return [];
  }
  const [decoded] = IDL.decode([GqlQueryRows], rowsBlob[0]);
  return (decoded as { rows: { columns: [string, unknown][] }[] }).rows.map(({ columns }) =>
    Object.fromEntries(columns.map(([key, value]) => [key, fromWireValue(value)])),
  );
}

function decodeRows(result: GqlQueryWireResult): Record<string, import("./types").ApiValue>[] {
  return decodeRowsBlob(result.rows_blob);
}

function toDecimalScales([scales]: WireDecimalScales): DecimalScales {
  return Object.fromEntries((scales ?? []).map(({ column, scale }) => [column, scale]));
}

function wireVariantName(value: WireVariant): string {
  const [name] = Object.keys(value);
  if (name === undefined) throw new Error("empty Candid variant");
  return name;
}

function toAskParameterValue(value: Record<string, unknown>): AskParameterValue {
  if ("Text" in value) return { Text: String(value.Text) };
  if ("Int" in value) {
    const raw = value.Int;
    return { Int: typeof raw === "bigint" ? raw : Number(raw) };
  }
  throw new Error("unsupported ask parameter value");
}

function toInterpretation(raw: RawInterpretation): Interpretation {
  return {
    status: wireVariantName(raw.status) as InterpretationStatus,
    operation: raw.operation[0] ?? null,
    parameters: raw.parameters.map(
      (parameter): AskParameter => ({
        name: parameter.name,
        value: toAskParameterValue(parameter.value),
      }),
    ),
    missing: raw.missing,
  };
}

function toAnswer(raw: RawAnswer): Answer {
  const rows = raw.rows[0];
  const failure = raw.failure[0];
  return {
    status: wireVariantName(raw.status) as AskStatus,
    interpretation: toInterpretation(raw.interpretation),
    rows: rows
      ? {
          row_count: rows.row_count,
          rows: decodeRowsBlob(rows.rows_blob),
          decimal_scales: toDecimalScales(rows.decimal_scales),
        }
      : null,
    failure: failure
      ? ({ kind: wireVariantName(failure.kind), message: failure.message } satisfies AskFailure)
      : null,
    candidates: raw.candidates.map((set) => ({
      parameter: set.parameter,
      requested: set.requested,
      candidates: set.candidates.map((candidate) => ({
        canonical: candidate.canonical,
        label: candidate.label[0] ?? null,
      })),
    })),
  };
}

function fromWireValue(value: unknown): import("./types").ApiValue {
  if (!value || typeof value !== "object") {
    throw new Error("invalid GQL wire value");
  }
  const record = value as Record<string, unknown>;
  if ("Record" in record) {
    return {
      Record: Object.fromEntries(
        (record.Record as [string, unknown][]).map(([key, nested]) => [key, fromWireValue(nested)]),
      ),
    };
  }
  if ("List" in record) {
    return { List: (record.List as unknown[]).map(fromWireValue) };
  }
  if ("ExtensionLeaf" in record || "ValueBinary" in record) {
    throw new Error("GQL extension values require a typed SDK decoder");
  }
  return value as import("./types").ApiValue;
}

function toGqlQueryResult(result: GqlQueryWireResult): GqlQueryResult {
  const phase =
    result.phase.length === 0 ? null : (Object.keys(result.phase[0])[0] as GqlQueryResult["phase"]);
  const token =
    result.token.length === 0
      ? null
      : {
          mutation_id: result.token[0].mutation_id,
          shards: result.token[0].shards.map((shard) => {
            const labelStatsSeq = shard.label_stats_seq[0];
            return labelStatsSeq === undefined
              ? { shard_id: shard.shard_id }
              : { shard_id: shard.shard_id, label_stats_seq: labelStatsSeq };
          }),
        };
  return {
    row_count: result.row_count,
    rows: decodeRows(result),
    phase,
    token,
    decimal_scales: toDecimalScales(result.decimal_scales),
  };
}

export interface GleaphTransportOptions {
  canisterId: string | Principal;
  host?: string;
  identity?: Identity;
  fetchRootKey?: boolean;
}

function principalFrom(canisterId: string | Principal): Principal {
  return typeof canisterId === "string" ? Principal.fromText(canisterId) : canisterId;
}

function encodeParams(params: Record<string, unknown>): Uint8Array {
  return encodeCanonicalGqlValue({ Record: toApiParams(params) });
}

function unwrapResult<T>(result: Result<T>): T {
  if ("Ok" in result) {
    return result.Ok;
  }
  const message = result.Err ? JSON.stringify(result.Err) : "unknown Gleaph canister error";
  throw new GleaphCanisterError(message, result);
}

class IcGleaphTransport implements GleaphTransport {
  constructor(private readonly actor: GleaphActor) {}

  async explain(request: ApiQueryRequest): Promise<ApiPlanResponse> {
    return unwrapResult<ApiPlanResponse>(await this.actor.explain(request.query));
  }

  async interpret(graphName: string, text: string): Promise<Interpretation> {
    return toInterpretation(
      unwrapResult<RawInterpretation>(await this.actor.interpret(graphName, text)),
    );
  }

  async ask(graphName: string, text: string, readMode?: ReadMode): Promise<Answer> {
    return toAnswer(
      unwrapResult<RawAnswer>(
        await this.actor.ask(graphName, text, readMode ?? { Eventual: null }),
      ),
    );
  }

  async gqlQuery(request: ApiQueryRequest): Promise<GqlQueryResult> {
    return toGqlQueryResult(
      unwrapResult<GqlQueryWireResult>(
        await this.actor.gql_query(request.query, encodeParams(request.params), { Eventual: null }),
      ),
    );
  }

  async sqlQuery(request: ApiQueryRequest): Promise<GqlQueryResult> {
    return toGqlQueryResult(
      unwrapResult<GqlQueryWireResult>(
        await this.actor.sql_query(request.query, encodeParams(request.params), { Eventual: null }),
      ),
    );
  }

  async cypherQuery(request: ApiQueryRequest): Promise<GqlQueryResult> {
    return toGqlQueryResult(
      unwrapResult<GqlQueryWireResult>(
        await this.actor.cypher_query(request.query, encodeParams(request.params), { Eventual: null }),
      ),
    );
  }

  async openMutationSession(): Promise<bigint> {
    return unwrapResult<bigint>(await this.actor.open_mutation_session());
  }

  async mutationStatus(
    graphName: string | null,
    request: MutationRequestId,
  ): Promise<MutationStatus> {
    return toMutationStatus(
      unwrapResult<RawMutationStatus>(
        await this.actor.mutation_status(graphOption(graphName), request.session, request.seq),
      ),
    );
  }

  async atomicInsert(request: AtomicInsertRequest): Promise<AtomicInsertOutcome> {
    return toAtomicInsertOutcome(
      unwrapResult<RawAtomicInsertResponse>(await this.actor.atomic_insert(request)),
    );
  }

  async atomicInsertStatus(
    graphName: string | null,
    request: MutationRequestId,
  ): Promise<AtomicInsertOutcome> {
    return toAtomicInsertOutcome(
      unwrapResult<RawAtomicInsertResponse>(
        await this.actor.atomic_insert_status(graphOption(graphName), request.session, request.seq),
      ),
    );
  }

  async gqlMutate(request: SessionMutation<ApiMutationRequest>): Promise<GqlQueryResult> {
    return toGqlQueryResult(
      unwrapResult<GqlQueryWireResult>(
        await this.actor.gql_mutate(request.query, encodeParams(request.params), request.request),
      ),
    );
  }

  async sqlMutate(request: SessionMutation<ApiMutationRequest>): Promise<GqlQueryResult> {
    return toGqlQueryResult(
      unwrapResult<GqlQueryWireResult>(
        await this.actor.sql_mutate(request.query, encodeParams(request.params), request.request),
      ),
    );
  }

  async cypherMutate(request: SessionMutation<ApiMutationRequest>): Promise<GqlQueryResult> {
    return toGqlQueryResult(
      unwrapResult<GqlQueryWireResult>(
        await this.actor.cypher_mutate(request.query, encodeParams(request.params), request.request),
      ),
    );
  }

  async prepare(request: ApiPrepareRequest): Promise<ApiPrepareResponse> {
    return unwrapResult<ApiPrepareResponse>(
      await this.actor.prepare(
        request.name,
        request.query,
        request.options ? [request.options] : [],
      ),
    );
  }

  async listPrepared(graphName: string): Promise<PreparedManifest> {
    return normalizeManifest(unwrapResult(await this.actor.list_prepared(graphName)));
  }

  async preparedQuery(request: ApiPreparedQueryRequest): Promise<GqlQueryResult> {
    const sort: [] | [{ key: string; direction: string }[]] =
      request.sort && request.sort.length > 0
        ? [request.sort.map(({ key, direction }) => ({ key, direction }))]
        : [];
    return toGqlQueryResult(
      unwrapResult<GqlQueryWireResult>(
        await this.actor.prepared_query(request.name, encodeParams(request.params), sort, {
          Eventual: null,
        }),
      ),
    );
  }

  async preparedMutate(
    request: SessionMutation<ApiPreparedMutationRequest>,
  ): Promise<GqlQueryResult> {
    return toGqlQueryResult(
      unwrapResult<GqlQueryWireResult>(
        await this.actor.prepared_mutate(
          request.name,
          encodeParams(request.params),
          request.request,
        ),
      ),
    );
  }

  async bulkLoad(command: BulkLoadCommand): Promise<BulkLoadResponse> {
    return unwrapResult<BulkLoadResponse>(await this.actor.bulk_load(command));
  }

  async bulkLoadStatus(request: BulkLoadStatusRequest): Promise<BulkLoadStatusPage> {
    return unwrapResult<BulkLoadStatusPage>(
      await this.actor.bulk_load_status(
        graphOption(request.graph_name),
        { session: request.job.session, seq: request.job.seq },
        request.receipt_cursor === undefined ? [] : [request.receipt_cursor],
        request.max_receipts,
      ),
    );
  }

  async dropPrepared(name: string): Promise<boolean> {
    unwrapResult<null>(await this.actor.drop_prepared(name));
    return true;
  }
}

export async function createGleaphTransport(
  options: GleaphTransportOptions,
): Promise<GleaphTransport> {
  const agentOptions: { host: string; identity?: Identity } = {
    host: options.host ?? "https://icp-api.io",
  };
  if (options.identity !== undefined) {
    agentOptions.identity = options.identity;
  }
  const agent = HttpAgent.createSync(agentOptions);
  if (options.fetchRootKey) {
    await agent.fetchRootKey();
  }
  const actor = Actor.createActor<GleaphActorMethods>(
    graphIdlFactory as unknown as ActorInterfaceFactory,
    {
      agent,
      canisterId: principalFrom(options.canisterId),
    },
  );
  return new IcGleaphTransport(actor);
}

export async function createGleaphClient(options: GleaphTransportOptions): Promise<GleaphClient> {
  const transport = await createGleaphTransport(options);
  return createGleaphClientFromTransport(transport);
}
