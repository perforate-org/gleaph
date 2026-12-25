import { Decimal } from "decimal.js";
import type { MutationRequest } from "./session.ts";
import type { Principal } from "@icp-sdk/core/principal";

/** TC39 Temporal types used by generated bindings and SDK conversions. */
export type { Temporal } from "@js-temporal/polyfill";

/**
 * A decimal of a GQL value (decimal.js), which has up to 38 digits, as many after the point.
 * Arithmetic rounds to 38 digits, as GQL does, half away from zero.
 */
export const GqlDecimal = Decimal.clone({ precision: 38, rounding: Decimal.ROUND_HALF_UP });
export type GqlDecimal = Decimal;

/** One value in the Router wire format (the `IcWireValue` candid mirror). */
export type ApiValue =
  | { Null: null }
  | { Bool: boolean }
  | { Int8: number }
  | { Int16: number }
  | { Int32: number }
  | { Int64: bigint | number }
  | { Uint8: number }
  | { Uint16: number }
  | { Uint32: number }
  | { Uint64: bigint | number }
  | { Int128: bigint | number }
  | { Uint128: bigint | number }
  | { Int256: Uint8Array }
  | { Uint256: Uint8Array }
  | { Float16: number }
  | { Float32: number }
  | { Float64: number }
  | { Float128: Uint8Array }
  | { Float256: Uint8Array }
  | { Decimal: Uint8Array }
  | { Text: string }
  | { Bytes: Uint8Array }
  | { Date: number }
  | { Time: bigint | number }
  | { LocalTime: bigint | number }
  | { DateTime: { seconds: bigint | number; nanos: number } }
  | { LocalDateTime: { seconds: bigint | number; nanos: number } }
  | { ZonedDateTime: { seconds: bigint | number; nanos: number; offset_seconds: number } }
  | { ZonedTime: { nanos: bigint | number; offset_seconds: number } }
  | { Duration: { months: number; nanos: bigint | number } }
  | { Principal: Principal | string }
  | { List: ApiValue[] }
  | { Path: ApiPathElement[] }
  | { Record: Record<string, ApiValue> };

export type ApiPathElement = { Vertex: Uint8Array } | { Edge: Uint8Array };

/** User-facing `ZonedTime` value: time of day with a fixed UTC offset. */
export interface GqlZonedTime {
  nanos: bigint;
  offset_seconds: number;
}

/** Semantic-type hint passed to `toApiValue` by generated code for exact wire conversion. */
export type ApiValueHint =
  | "Null"
  | "Bool"
  | "Int8"
  | "Int16"
  | "Int32"
  | "Int64"
  | "Uint8"
  | "Uint16"
  | "Uint32"
  | "Uint64"
  | "Int128"
  | "Uint128"
  | "Int256"
  | "Uint256"
  | "Float16"
  | "Float32"
  | "Float64"
  | "Float128"
  | "Float256"
  | "Decimal"
  | "Text"
  | "Bytes"
  | "Date"
  | "Time"
  | "LocalTime"
  | "DateTime"
  | "LocalDateTime"
  | "ZonedDateTime"
  | "ZonedTime"
  | "Duration"
  | "Principal"
  | "List"
  | "Path"
  | "Record";

export interface ApiQueryRequest {
  query: string;
  /** Wire-typed params: plain values are auto-encoded (string → Text, bigint → Int64, ...);
   * pass an explicit [`ApiValue`] when inference would pick a different wire type. */
  params: Record<string, unknown | ApiValue>;
}

export interface ApiMutationRequest {
  query: string;
  params: Record<string, unknown | ApiValue>;
  /** The session request to send under. Omit it for a new mutation (the client allocates the
   * next request of its session); pass the earlier one to retry. */
  request?: MutationRequest;
}

export interface ApiPrepareRequest {
  name: string;
  query: string;
  options?: PreparedOptions;
}

export interface ApiPreparedQueryRequest {
  name: string;
  params: Record<string, ApiValue>;
  sort?: PreparedSortSpec[];
}

export interface ApiPreparedMutationRequest extends ApiPreparedQueryRequest {
  /** The session request to send under. Omit it for a new mutation; pass the earlier one to
   * retry. */
  request?: MutationRequest;
}

export interface PreparedOptions {
  description?: string;
  allowed_sorts?: PreparedSortKey[];
  default_sort?: PreparedSortSpec[];
}

export interface PreparedSortKey {
  key: string;
  label?: string;
  direction?: "asc" | "desc";
}

export interface PreparedSortSpec {
  key: string;
  direction: "asc" | "desc";
}

export interface ApiPlanSummary {
  estimated_rows?: number | null;
  estimated_cost?: number | null;
  has_dml: boolean;
  dml_error_count: number;
  dml_warning_count: number;
  type_warning_count: number;
}

export interface ApiExecutionSummary {
  row_count: number;
  warning_count: number;
  had_dml: boolean;
}

export interface ApiExecutionResult {
  rows: Record<string, ApiValue>[];
  warnings: string[];
  summary: ApiExecutionSummary;
}

export interface ApiUseGraphPushdownInfo {
  graph_name: string;
  supported: boolean;
  reason?: string | null;
}

export interface ApiPlanResponse {
  explain: string;
  summary: ApiPlanSummary;
  use_graph_pushdown: ApiUseGraphPushdownInfo[];
}

export interface ApiPreparedParameterInfo {
  name: string;
  required: boolean;
  nullable: boolean;
  inferred: boolean;
  type_hints: string[];
}

export interface ApiPreparedColumnInfo {
  name: string;
  type_hints: string[];
}

export interface ApiPreparedQueryInfo {
  name: string;
  description?: string | null;
  kind: "Query" | "Update";
  parameters: ApiPreparedParameterInfo[];
  result: { columns: ApiPreparedColumnInfo[] };
  supports_consistency: boolean;
  supports_idempotency: boolean;
  allowed_sorts: PreparedSortSpec[];
  use_graph_pushdown: ApiUseGraphPushdownInfo[];
  explain: string;
}

export interface ApiTypeDiagnostic {
  severity: "error" | "warning" | "info";
  message: string;
  span: { start: number; end: number };
  kind: string;
}

export interface ApiPrepareResponse {
  diagnostics: ApiTypeDiagnostic[];
  prepared: ApiPreparedQueryInfo;
}

/**
 * How many digits after the point the decimals of each result column are written with, for the
 * columns whose type declares it: 2 for a `DECIMAL(10, 2)`. A decimal itself keeps no zeros at its
 * end, so pass a column's entry to `decimalText` to write `2.50` and not `2.5`.
 */
export type DecimalScales = Readonly<Record<string, number>>;

/** Decoded result returned by Router GQL query and prepared-query calls. */
export interface GqlQueryResult<Row = Record<string, ApiValue>> {
  row_count: bigint;
  rows: Row[];
  phase: MutationLifecyclePhase | null;
  token: MutationToken | null;
  decimal_scales: DecimalScales;
}

/** Result returned by Router update calls that expose only the affected row count, with the
 * session request it ran under. */
export interface GqlMutationResult {
  row_count: bigint;
  request: MutationRequest;
}

/** Pull-based status of one mutation request (`mutation_status`). */
export interface MutationStatus {
  phase: MutationLifecyclePhase;
  last_error: string | null;
  /** `none` when terminal or converging on its own, else the step the caller should take. */
  next_action: string;
}

export type MutationLifecyclePhase =
  | "Routing"
  | "CanonicalPending"
  | "CanonicalCommitted"
  | "ProjectionPending"
  | "Completed"
  | "Failed";

export interface MutationTokenShard {
  shard_id: number;
  label_stats_seq?: bigint | null;
}

export interface MutationToken {
  mutation_id: bigint;
  shards: MutationTokenShard[];
}

export type ReadMode = { Eventual: null } | { AtLeast: MutationToken };

/** Terminal state of an interpretation. */
export type InterpretationStatus = "Answered" | "NeedsInput" | "Unsupported";

/** Terminal state of an answer. */
export type AskStatus = InterpretationStatus | "Failed";

/** Stable execution failure class. */
export type AskFailureKind = "Authorization" | "Catalog" | "Execution" | "ResponseTooLarge";

/** One typed parameter resolved by interpretation. */
export type AskParameterValue = { Text: string } | { Int: bigint | number };

/** One resolved parameter. */
export interface AskParameter {
  name: string;
  value: AskParameterValue;
}

/** What the Router understood from one question. */
export interface Interpretation {
  status: InterpretationStatus;
  operation?: string | null;
  parameters: AskParameter[];
  missing: string[];
}

/** Execution failure for an otherwise valid interpretation. */
export interface AskFailure {
  kind: AskFailureKind;
  message: string;
}

/** Materialized answer rows. */
export interface AnswerRows {
  row_count: bigint;
  rows: Record<string, ApiValue>[];
  decimal_scales: DecimalScales;
}

/** One canonical candidate for an ambiguous parameter resolution. */
export interface AskCandidate {
  canonical: string;
  label?: string | null;
}

/** Candidate set for one parameter that resolved to more than one value. */
export interface AskParameterCandidates {
  parameter: string;
  requested: string;
  candidates: AskCandidate[];
}

/** Natural-language answer from `Router.ask`. */
export interface Answer {
  status: AskStatus;
  interpretation: Interpretation;
  rows?: AnswerRows | null;
  failure?: AskFailure | null;
  candidates: AskParameterCandidates[];
}

export interface PreparedManifestGraph {
  id: string;
  name?: string | null;
}

export type PreparedSemanticType =
  | "Null"
  | "Bool"
  | "Int8"
  | "Int16"
  | "Int32"
  | "Int64"
  | "Int128"
  | "Int256"
  | "Uint8"
  | "Uint16"
  | "Uint32"
  | "Uint64"
  | "Uint128"
  | "Uint256"
  | "Float16"
  | "Float32"
  | "Float64"
  | "Float128"
  | "Float256"
  | "Decimal"
  | "Text"
  | "Bytes"
  | "Date"
  | "Time"
  | "LocalTime"
  | "DateTime"
  | "LocalDateTime"
  | "ZonedDateTime"
  | "ZonedTime"
  | "Duration"
  | "Principal"
  | "Path"
  | { List: { element: PreparedSemanticType } }
  | { Record: { fields: PreparedManifestRecordField[] } };

export interface PreparedManifestParameter {
  name: string;
  description?: string | null;
  required: boolean;
  nullable: boolean;
  semantic_type: PreparedSemanticType;
  resolver?: string | null;
}

export interface PreparedManifestRecordField {
  name: string;
  semantic_type: PreparedSemanticType;
  nullable: boolean;
}

export interface PreparedManifestColumn {
  name: string;
  semantic_type: PreparedSemanticType;
  nullable: boolean;
}

export interface PreparedManifestResultSchema {
  columns: PreparedManifestColumn[];
}

export type PreparedManifestOperationKind = "Query" | "Update";

export interface PreparedManifestSortKey {
  key: string;
  label?: string | null;
}

export interface PreparedManifestOperation {
  name: string;
  description?: string | null;
  kind: PreparedManifestOperationKind;
  parameters: PreparedManifestParameter[];
  result: PreparedManifestResultSchema;
  supports_consistency: boolean;
  supports_idempotency: boolean;
  allowed_sorts: PreparedManifestSortKey[];
}

export interface PreparedManifest {
  manifest_version: number;
  graph: PreparedManifestGraph;
  operations: PreparedManifestOperation[];
}
