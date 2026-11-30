import { encodeCanonicalGqlValue } from "./canonical-value.ts";
import type { ApiValue, MutationStatus } from "./types.ts";
import type { MutationRequest } from "./session.ts";

const ENCODED_VERTEX_ID_BYTES = 8;
const MAX_ATOMIC_INSERT_OPERATIONS = 1024;
const MAX_GRAPH_NAME_BYTES = 256;
const MAX_INLINE_PROPERTY_BYTES = 0xffff;
const utf8 = new TextEncoder();

export type CandidOption<T> = [] | [T];

export type AtomicInsertRequest = { V1: AtomicInsertRequestV1 };

export interface AtomicInsertRequestV1 {
  mutation_request: MutationRequest;
  graph_name: CandidOption<string>;
  operations: AtomicInsertOperation[];
}

/** Durable receipt of one atomic insert, present once the canonical write committed. */
export interface AtomicInsertReceiptV1 {
  logical_operation_count: bigint;
  logical_vertex_count: bigint;
  logical_edge_count: bigint;
  allocated_vertex_ids: Uint8Array[];
}

/** Result of `atomic_insert` / `atomic_insert_status`. */
export interface AtomicInsertResponse {
  status: MutationStatus;
  receipt: AtomicInsertReceiptV1 | null;
  /** The session request the insert ran under (set by the client). */
  request: MutationRequest;
}

export type AtomicInsertOperation = { Vertex: AtomicInsertVertex } | { Edge: AtomicInsertEdge };

export interface AtomicInsertVertex {
  vertex_labels: string[];
  initial_properties: AtomicInsertProperty[];
}

export interface AtomicInsertEdge {
  source: AtomicInsertEndpoint;
  target: AtomicInsertEndpoint;
  directed: boolean;
  edge_label_name: CandidOption<string>;
  inline_property: CandidOption<Uint8Array>;
  initial_edge_properties: AtomicInsertProperty[];
}

export type AtomicInsertEndpoint = { Existing: Uint8Array } | { NewVertexOrdinal: number };

export interface AtomicInsertProperty {
  property_name: string;
  value: Uint8Array;
}

export interface AtomicInsertRequestInput {
  /** The session request (from `client.mutationRequest()`); retries reuse it with identical
   * operations. */
  request: MutationRequest;
  /** Logical graph; omitted for the caller's default (HOME) graph. */
  graph_name?: string;
  operations: AtomicInsertOperationInput[];
}

export type AtomicInsertOperationInput =
  | { vertex: AtomicInsertVertexInput }
  | { edge: AtomicInsertEdgeInput };

export interface AtomicInsertVertexInput {
  vertex_labels?: string[];
  initial_properties?: Record<string, ApiValue>;
}

export interface AtomicInsertEdgeInput {
  source: AtomicInsertEndpointInput;
  target: AtomicInsertEndpointInput;
  directed: boolean;
  edge_label_name?: string;
  inline_property?: ApiValue;
  initial_edge_properties?: Record<string, ApiValue>;
}

export type AtomicInsertEndpointInput = { existing: Uint8Array } | { new_vertex_ordinal: number };

function sortUtf8(left: string, right: string): number {
  const leftBytes = utf8.encode(left);
  const rightBytes = utf8.encode(right);
  const length = Math.min(leftBytes.length, rightBytes.length);
  for (let index = 0; index < length; index += 1) {
    if (leftBytes[index] !== rightBytes[index]) return leftBytes[index]! - rightBytes[index]!;
  }
  return leftBytes.length - rightBytes.length;
}

function option<T>(value: T | undefined): CandidOption<T> {
  return value === undefined ? [] : [value];
}

function properties(values: Record<string, ApiValue> | undefined): AtomicInsertProperty[] {
  const entries = Object.entries(values ?? {});
  if (entries.some(([name]) => name.length === 0)) {
    throw new Error("property_name must not be empty");
  }
  entries.sort(([left], [right]) => sortUtf8(left, right));
  return entries.map(([property_name, value]) => ({
    property_name,
    value: encodeCanonicalGqlValue(value),
  }));
}

function endpoint(
  value: AtomicInsertEndpointInput,
  ordinal: number,
  vertexCount: number,
): AtomicInsertEndpoint {
  if ("existing" in value) {
    if (value.existing.byteLength !== ENCODED_VERTEX_ID_BYTES) {
      throw new Error(
        `operations[${ordinal}] endpoint must be exactly ${ENCODED_VERTEX_ID_BYTES} bytes`,
      );
    }
    return { Existing: value.existing };
  }
  if (
    !Number.isInteger(value.new_vertex_ordinal) ||
    value.new_vertex_ordinal < 0 ||
    value.new_vertex_ordinal >= vertexCount
  ) {
    throw new Error(`operations[${ordinal}] new_vertex_ordinal is out of range`);
  }
  return { NewVertexOrdinal: value.new_vertex_ordinal };
}

/** Build the Candid-shaped request accepted by the Router `atomic_insert` update method. */
export function makeAtomicInsertRequest(input: AtomicInsertRequestInput): AtomicInsertRequest {
  if (input.request.ack_below > input.request.seq) {
    throw new Error("request.ack_below must not exceed request.seq");
  }
  if (input.graph_name !== undefined) {
    const graphBytes = utf8.encode(input.graph_name).byteLength;
    if (graphBytes === 0 || graphBytes > MAX_GRAPH_NAME_BYTES) {
      throw new Error("graph_name must be 1..=256 UTF-8 bytes when present");
    }
  }
  if (input.operations.length === 0 || input.operations.length > MAX_ATOMIC_INSERT_OPERATIONS) {
    throw new Error("operations must contain 1..=1024 entries");
  }

  const vertexCount = input.operations.filter((operation) => "vertex" in operation).length;
  return {
    V1: {
      mutation_request: { ...input.request },
      graph_name: option(input.graph_name),
      operations: input.operations.map((operation, ordinal) => {
        if ("vertex" in operation) {
          const labels = [...(operation.vertex.vertex_labels ?? [])];
          if (labels.some((label) => label.length === 0)) {
            throw new Error(`operations[${ordinal}].vertex_labels must not contain empty names`);
          }
          labels.sort(sortUtf8);
          return {
            Vertex: {
              vertex_labels: labels,
              initial_properties: properties(operation.vertex.initial_properties),
            },
          };
        }

        const item = operation.edge;
        if (item.edge_label_name === "") {
          throw new Error(`operations[${ordinal}].edge_label_name must not be empty`);
        }
        const inline =
          item.inline_property === undefined
            ? undefined
            : encodeCanonicalGqlValue(item.inline_property);
        if (inline !== undefined && inline.byteLength > MAX_INLINE_PROPERTY_BYTES) {
          throw new Error(`operations[${ordinal}].inline_property exceeds 65535 bytes`);
        }
        return {
          Edge: {
            source: endpoint(item.source, ordinal, vertexCount),
            target: endpoint(item.target, ordinal, vertexCount),
            directed: item.directed,
            edge_label_name: option(item.edge_label_name),
            inline_property: option(inline),
            initial_edge_properties: properties(item.initial_edge_properties),
          },
        };
      }),
    },
  };
}
