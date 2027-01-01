/**
 * The declared response types against a real server (Issue #4288).
 *
 * The unit tests replay canned responses, so they cannot see a declared type
 * that the server does not send. Each test here reads the declared fields and
 * checks their values. `npm run typecheck` compiles this file: a field that the
 * type does not have fails there, and a field that the server does not send
 * fails here.
 */

import { afterAll, beforeAll, describe, expect, it } from 'vitest';
import { AletheiaClient, type EdgeEntity, type NodeEntity } from '../src/index.js';
import { startDaemon, type Daemon } from './daemon.js';

const BORN = '2020-01-01T00:00:00Z';
const LATER = '2024-01-01T00:00:00Z';
const MICROS = /^\d+$/;

/** Epoch microseconds of `iso`, as the server prints them. */
const micros = (iso: string): string => String(Date.parse(iso) * 1000);

let daemon: Daemon | undefined;
let db: AletheiaClient;
let node: NodeEntity;
let edge: EdgeEntity;
/** A transaction time after both versions of `node` and `edge`. */
let recorded: string;

beforeAll(async () => {
  daemon = await startDaemon();
  db = new AletheiaClient({ baseUrl: daemon.baseUrl, apiKey: daemon.apiKey });
  await db.enableVectorIndex({ propertyName: 'embedding', dimensions: 2 });
  node = await db.createNode({
    label: 'Person',
    properties: { name: 'Alice', embedding: [1, 0] },
    validTime: BORN,
    provenance: { source: 'hr' },
  });
  const other = await db.createNode({
    label: 'Person',
    properties: { name: 'Bob', embedding: [0, 1] },
    validTime: BORN,
  });
  edge = await db.createEdge({
    sourceId: node.id,
    targetId: other.id,
    label: 'KNOWS',
    properties: { weight: 1 },
    validTime: BORN,
  });
  await db.updateNode({ nodeId: node.id, properties: { name: 'Alicia' } });
  await db.updateEdge({ edgeId: edge.id, properties: { weight: 2 } });
  const latest = (await db.getEdgeHistory(edge.id)).versions.at(-1);
  recorded = latest!.transaction_from;
}, 60_000);

afterAll(async () => {
  await daemon?.stop();
});

describe('point-in-time reads', () => {
  it('getNodeAtTime', async () => {
    const past = await db.getNodeAtTime({
      nodeId: node.id,
      validTime: LATER,
      transactionTime: Number(recorded),
    });
    expect(past.node.id).toBe(node.id);
    expect(past.node.properties['name']).toBe('Alice');
    expect(past.node.temporal?.valid_from).toBe('2020-01-01T00:00:00.000000Z');
    expect(past.valid_time).toBe(micros(LATER));
    expect(past.transaction_time).toBe(recorded);
  });

  it('getNodeAtTime without a transaction time', async () => {
    const past = await db.getNodeAtTime({ nodeId: node.id, validTime: LATER });
    expect(past.node.properties['name']).toBe('Alice');
    expect(past.transaction_time).toBe('now');
  });

  it('getNodeAtValidTime', async () => {
    const past = await db.getNodeAtValidTime({ nodeId: node.id, validTime: LATER });
    expect(past.node.properties['name']).toBe('Alice');
    expect(past.valid_time).toBe(micros(LATER));
    expect(past.transaction_time).toBeUndefined();
  });

  it('getNodeAtTransactionTime', async () => {
    const past = await db.getNodeAtTransactionTime({
      nodeId: node.id,
      transactionTime: Number(recorded),
    });
    expect(past.node.properties['name']).toBe('Alicia');
    expect(past.transaction_time).toBe(recorded);
    expect(past.valid_time).toBeUndefined();
  });

  it('getEdgeAtTime', async () => {
    const past = await db.getEdgeAtTime({
      edgeId: edge.id,
      validTime: LATER,
      transactionTime: Number(recorded),
    });
    expect(past.edge.source_id).toBe(node.id);
    expect(past.edge.properties['weight']).toBe(1);
    expect(past.valid_time).toBe(micros(LATER));
    expect(past.transaction_time).toBe(recorded);
  });

  it('getEdgeAtValidTime', async () => {
    const past = await db.getEdgeAtValidTime({ edgeId: edge.id, validTime: LATER });
    expect(past.edge.properties['weight']).toBe(1);
    expect(past.valid_time).toBe(micros(LATER));
    expect(past.transaction_time).toBeUndefined();
  });

  it('getEdgeAtTransactionTime', async () => {
    const past = await db.getEdgeAtTransactionTime({
      edgeId: edge.id,
      transactionTime: Number(recorded),
    });
    expect(past.edge.properties['weight']).toBe(2);
    expect(past.transaction_time).toBe(recorded);
    expect(past.valid_time).toBeUndefined();
  });
});

describe('history reads', () => {
  it('getNodeHistory', async () => {
    const history = await db.getNodeHistory(node.id);
    expect(history.node_id).toBe(node.id);
    expect(history.version_count).toBe(2);
    const [first, second] = history.versions;
    expect(first).toMatchObject({
      label: 'Person',
      version_id: node.version_id,
      version_number: 1,
      valid_from: micros(BORN),
      valid_to: null,
    });
    expect(first!.properties['name']).toBe('Alice');
    expect(first!.provenance?.source).toBe('hr');
    expect(first!.transaction_from).toMatch(MICROS);
    expect(first!.transaction_to).toBe(second!.transaction_from);
    expect(second!.version_number).toBe(2);
    expect(second!.transaction_to).toBeNull();
    // The server records the key that wrote, also for a write without provenance.
    expect(second!.provenance).toEqual({ principal: 'bootstrap-admin' });
  });

  it('getNodeHistory under a budget', async () => {
    const history = await db.getNodeHistory(node.id, { maxResponseTokens: 100_000 });
    expect(history.budget?.['applied']).toBeDefined();
    expect(history.versions).toHaveLength(2);
  });

  it('getEdgeHistory', async () => {
    const history = await db.getEdgeHistory(edge.id);
    expect(history.edge_id).toBe(edge.id);
    expect(history.version_count).toBe(2);
    const [first, second] = history.versions;
    expect(first!.version_id).toBe(edge.version_id);
    expect(first!.valid_from).toBe(micros(BORN));
    expect(first!.properties['weight']).toBe(1);
    expect(second!.properties['weight']).toBe(2);
  });
});

describe('query', () => {
  it('describes each column', async () => {
    const result = await db.query({ language: 'aql', query: 'MATCH (n:Person) RETURN n' });
    expect(result.row_count).toBe(2);
    expect(result.rows).toHaveLength(2);
    expect(result.columns.map((column) => column.name)).toEqual([
      'entity',
      'score',
      'path',
      'timestamp',
    ]);
    for (const column of result.columns) {
      expect(column.type).toEqual(expect.any(String));
      expect(column.description).toEqual(expect.any(String));
    }
  });

  it('pages with a cursor', async () => {
    const query = { language: 'aql', query: 'MATCH (n:Person) RETURN n' } as const;
    const first = await db.query({ ...query, limit: 1, useCursor: true });
    const second = await db.query({ ...query, cursor: first.cursor });
    expect(first.rows).toHaveLength(1);
    expect(second.rows).toHaveLength(1);
    expect(second.rows).not.toEqual(first.rows);
  });

  it('splits a scan into parallel cursors', async () => {
    const query = { language: 'aql', query: 'MATCH (n:Person) RETURN n' } as const;
    const { cursors = [] } = await db.query({ ...query, parallel: 2 });
    const pages = await Promise.all(cursors.map((cursor) => db.query({ ...query, cursor })));
    expect(pages.flatMap((page) => page.rows)).toHaveLength(2);
  });
});

describe('hybridQuery', () => {
  it('gives each node with its score', async () => {
    const result = await db.hybridQuery({ queryEmbedding: [1, 0] });
    const best = result.results[0]!;
    expect(best.node.id).toBe(node.id);
    expect(best.similarity_score).toBeCloseTo(1);
    expect(best.timestamp).toBeNull();
    expect(best.traversal_path).toBeNull();
    expect(result.vector_property).toBe('embedding');
    expect(result.temporal_query).toBeUndefined();
  });

  it('has no score without an embedding', async () => {
    const result = await db.hybridQuery({ startNodeId: node.id, traverseEdge: 'KNOWS' });
    expect(result.results[0]!.node.properties['name']).toBe('Bob');
    expect(result.results[0]!.similarity_score).toBeNull();
    expect(result.vector_property).toBeUndefined();
  });

  it('echoes the time of a point-in-time query', async () => {
    const result = await db.hybridQuery({ queryEmbedding: [1, 0], validTime: LATER });
    expect(result.temporal_query).toEqual({ valid_time: micros(LATER), transaction_time: null });
    expect(result.results[0]!.timestamp).toBe(micros(LATER));
  });
});
