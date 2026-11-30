import type { AtomicInsertProperty, AtomicInsertVertex } from "./atomic.ts";
import type { MutationRequest, MutationRequestId } from "./session.ts";

const ENCODED_VERTEX_ID_BYTES = 8;
const MAX_ATOMIC_INSERT_OPERATIONS = 1024;
const MAX_GRAPH_NAME_BYTES = 256;
const MAX_BULK_LOAD_RECEIPTS_PER_PAGE = 64;
const MAX_INLINE_PROPERTY_BYTES = 0xffff;
const utf8 = new TextEncoder();

export type BulkLoadEdge = {
  source: Uint8Array;
  target: Uint8Array;
  directed: boolean;
  edge_label_name: [] | [string];
  inline_property: [] | [Uint8Array];
  initial_edge_properties: AtomicInsertProperty[];
};

export type BulkLoadChunk = { Vertices: AtomicInsertVertex[] } | { Edges: BulkLoadEdge[] };

/**
 * A durable bulk-load job: the mutation request that started it (`seq` of the caller's
 * mutation `session`). Append, Finalize and Abort name the job and renew the session; none of
 * them takes a sequence number of its own, and they keep working after the Start request is
 * acknowledged.
 */
export type BulkLoadJobId = MutationRequestId;

export type BulkLoadCommand =
  | { Start: { graph_name: [] | [string]; request: MutationRequest } }
  | {
      Append: {
        graph_name: [] | [string];
        job: BulkLoadJobId;
        chunk_index: number;
        chunk: BulkLoadChunk;
      };
    }
  | { Finalize: { graph_name: [] | [string]; job: BulkLoadJobId } }
  | { Abort: { graph_name: [] | [string]; job: BulkLoadJobId } };

export type AtomicInsertReceipt = {
  logical_operation_count: bigint;
  logical_vertex_count: bigint;
  logical_edge_count: bigint;
  allocated_vertex_ids: Uint8Array[];
};

export type BulkLoadResponse =
  | { Started: { next_chunk_index: number } }
  | {
      Appended: {
        chunk_index: number;
        next_offset: number;
        receipt: AtomicInsertReceipt;
      };
    }
  | { FinalizeAccepted: { state: BulkLoadPublicState } }
  | { AbortAccepted: { state: BulkLoadPublicState } };

export type BulkLoadPublicState =
  | { Open: null }
  | { AppendPending: null }
  | { FinalizePending: null }
  | { AbortPending: null }
  | { Completed: null }
  | { Aborted: null }
  | { Failed: { reason: string } };

export type BulkLoadChunkReceipt = {
  chunk_index: number;
  receipt: AtomicInsertReceipt;
};

export type BulkLoadStatusPage = {
  state: BulkLoadPublicState;
  next_chunk_index: number;
  committed_chunk_count: number;
  completed_chunk_count: number;
  terminal_at_ns: [] | [bigint];
  expires_at_ns: [] | [bigint];
  receipts: BulkLoadChunkReceipt[];
  next_receipt_cursor: [] | [number];
};

export type BulkLoadStatusRequest = {
  /** Logical graph; omitted for the caller's default (HOME) graph. */
  graph_name?: string;
  job: BulkLoadJobId;
  receipt_cursor?: number;
  max_receipts: number;
};

function graphOption(graphName: string | undefined): [] | [string] {
  if (graphName === undefined) return [];
  const graphBytes = utf8.encode(graphName).byteLength;
  if (graphBytes === 0 || graphBytes > MAX_GRAPH_NAME_BYTES) {
    throw new Error("graph_name must be 1..=256 UTF-8 bytes when present");
  }
  return [graphName];
}

function jobId(job: BulkLoadJobId): BulkLoadJobId {
  if (job.session < 0n || job.seq < 0n) throw new Error("job session and seq must be nat64");
  return { session: job.session, seq: job.seq };
}

function validateChunk(chunk: BulkLoadChunk): void {
  const count = "Vertices" in chunk ? chunk.Vertices.length : chunk.Edges.length;
  if (count === 0 || count > MAX_ATOMIC_INSERT_OPERATIONS) {
    throw new Error("bulk-load chunk must contain 1..=1024 operations");
  }
  if ("Vertices" in chunk) {
    for (const [index, vertex] of chunk.Vertices.entries()) {
      if (vertex.vertex_labels.some((label) => label.length === 0)) {
        throw new Error(`chunk.Vertices[${index}] contains an empty vertex label`);
      }
      const propertyNames = new Set<string>();
      for (const property of vertex.initial_properties) {
        if (property.property_name.length === 0 || propertyNames.has(property.property_name)) {
          throw new Error(`chunk.Vertices[${index}] contains a duplicate or empty property name`);
        }
        propertyNames.add(property.property_name);
      }
    }
    return;
  }
  for (const [index, edge] of chunk.Edges.entries()) {
    if (
      edge.source.byteLength !== ENCODED_VERTEX_ID_BYTES ||
      edge.target.byteLength !== ENCODED_VERTEX_ID_BYTES
    ) {
      throw new Error(
        `chunk.Edges[${index}] endpoints must be exactly ${ENCODED_VERTEX_ID_BYTES} bytes`,
      );
    }
    if (edge.edge_label_name.length === 1 && edge.edge_label_name[0] === "") {
      throw new Error(`chunk.Edges[${index}] edge_label_name must not be empty`);
    }
    if (
      edge.inline_property.length === 1 &&
      edge.inline_property[0].byteLength > MAX_INLINE_PROPERTY_BYTES
    ) {
      throw new Error(`chunk.Edges[${index}] inline_property exceeds 65535 bytes`);
    }
    const propertyNames = new Set<string>();
    for (const property of edge.initial_edge_properties) {
      if (property.property_name.length === 0 || propertyNames.has(property.property_name)) {
        throw new Error(`chunk.Edges[${index}] contains a duplicate or empty property name`);
      }
      propertyNames.add(property.property_name);
    }
  }
}

/**
 * Start a job under `request` (from `client.mutationRequest()`); the job is then
 * `{ session: request.session, seq: request.seq }`. `client.bulkLoad` stamps the request's
 * acknowledgement mark when it sends it.
 */
export function makeBulkLoadStartCommand(input: {
  graph_name?: string;
  request: MutationRequest;
}): BulkLoadCommand {
  return {
    Start: {
      graph_name: graphOption(input.graph_name),
      request: { ...input.request },
    },
  };
}

export function makeBulkLoadAppendCommand(input: {
  graph_name?: string;
  job: BulkLoadJobId;
  chunk_index: number;
  chunk: BulkLoadChunk;
}): BulkLoadCommand {
  const graph_name = graphOption(input.graph_name);
  if (!Number.isInteger(input.chunk_index) || input.chunk_index < 0) {
    throw new Error("chunk_index must be a non-negative integer");
  }
  validateChunk(input.chunk);
  return {
    Append: {
      graph_name,
      job: jobId(input.job),
      chunk_index: input.chunk_index,
      chunk: input.chunk,
    },
  };
}

export function makeBulkLoadFinalizeCommand(input: {
  graph_name?: string;
  job: BulkLoadJobId;
}): BulkLoadCommand {
  return { Finalize: { graph_name: graphOption(input.graph_name), job: jobId(input.job) } };
}

export function makeBulkLoadAbortCommand(input: {
  graph_name?: string;
  job: BulkLoadJobId;
}): BulkLoadCommand {
  return { Abort: { graph_name: graphOption(input.graph_name), job: jobId(input.job) } };
}

export type BulkLoadCommandInput =
  | ({ kind: "Start" } & Parameters<typeof makeBulkLoadStartCommand>[0])
  | ({ kind: "Append" } & Parameters<typeof makeBulkLoadAppendCommand>[0])
  | ({ kind: "Finalize" } & Parameters<typeof makeBulkLoadFinalizeCommand>[0])
  | ({ kind: "Abort" } & Parameters<typeof makeBulkLoadAbortCommand>[0]);

export function makeBulkLoadCommand(input: BulkLoadCommandInput): BulkLoadCommand {
  switch (input.kind) {
    case "Start":
      return makeBulkLoadStartCommand(input);
    case "Append":
      return makeBulkLoadAppendCommand(input);
    case "Finalize":
      return makeBulkLoadFinalizeCommand(input);
    case "Abort":
      return makeBulkLoadAbortCommand(input);
  }
}

export function makeBulkLoadStatusRequest(input: BulkLoadStatusRequest): BulkLoadStatusRequest {
  graphOption(input.graph_name);
  jobId(input.job);
  if (
    !Number.isInteger(input.max_receipts) ||
    input.max_receipts < 1 ||
    input.max_receipts > MAX_BULK_LOAD_RECEIPTS_PER_PAGE
  ) {
    throw new Error("max_receipts must be in 1..=64");
  }
  if (
    input.receipt_cursor !== undefined &&
    (!Number.isInteger(input.receipt_cursor) || input.receipt_cursor < 0)
  ) {
    throw new Error("receipt_cursor must be a non-negative integer when provided");
  }
  return { ...input };
}
