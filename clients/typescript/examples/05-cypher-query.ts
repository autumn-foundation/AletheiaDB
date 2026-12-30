/**
 * Example 5 — read-only Cypher/AQL query, schema discovery, and stats.
 *
 * `query`, `getSchema`, `databaseStats`, and `temporalExtent` wrap the now-live
 * autumn-server routes (`/query`, `/schema`, `/database_stats`,
 * `/temporal_extent`). The `query` tool is read-only: mutating clauses are
 * rejected server-side before execution. Type-clean under `strict: true`.
 *
 * Cypher needs a server built with `--features cypher`, as in the README's
 * Quickstart. Without it, use `language: 'aql'` and inline the values: AQL has
 * no `$param` bindings.
 */
import { AletheiaClient } from '../src/index.js';

async function main(): Promise<void> {
  const db = new AletheiaClient({
    baseUrl: process.env['ALETHEIA_URL'] ?? 'http://localhost:1963',
    apiKey: process.env['ALETHEIA_API_KEY'],
  });

  const alice = await db.createNode({ label: 'Person', properties: { name: 'Alice' } });
  const bob = await db.createNode({ label: 'Person', properties: { name: 'Bob' } });
  await db.createEdge({ sourceId: alice.id, targetId: bob.id, label: 'KNOWS' });

  // 1. A single declarative, read-only statement with a $param binding.
  const result = await db.query({
    language: 'cypher',
    query: 'MATCH (n:Person {name: $name})-[:KNOWS]->(friend) RETURN friend',
    params: { name: 'Alice' },
    limit: 25,
  });
  console.log(`${result.row_count} row(s):`, JSON.stringify(result.rows));

  // 2. Discover the graph's schema (labels, edge types, property keys).
  const schema = await db.getSchema();
  console.log('schema:', JSON.stringify(schema.node_labels));

  // 3. A holistic database snapshot and the queryable bi-temporal extent.
  const stats = await db.databaseStats();
  console.log('current:', JSON.stringify(stats.current));

  const extent = await db.temporalExtent({ byLabel: true });
  console.log('valid-time extent:', JSON.stringify(extent.valid_time));
}

main().catch((err: unknown) => {
  console.error('cypher query example failed:', err);
  process.exitCode = 1;
});
