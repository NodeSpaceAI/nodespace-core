/**
 * Counts full literals of core types in a source text. Used by the ratchet in
 * `design/fixture-literal-ceiling.test.ts`, which says what a full literal is.
 *
 * The source is parsed with the TypeScript compiler, so quotes in regular
 * expressions, literals inside template strings and destructuring patterns are
 * all read correctly: only an object literal expression is counted.
 */
import ts from 'typescript';

export type LiteralKind = 'node' | 'task' | 'schemaNode' | 'schemaField' | 'chat';

const ENVELOPE = ['id', 'nodeType', 'content', 'version', 'createdAt', 'modifiedAt'];
const SCHEMA_FIELD = ['name', 'friendlyName', 'type', 'protection', 'indexed'];

function hasAll(keys: Set<string>, wanted: string[]): boolean {
  return wanted.every((k) => keys.has(k));
}

/** The core type an object literal with these own keys is a full literal of, if any. */
export function classifyKeys(keys: Set<string>): LiteralKind | null {
  if (hasAll(keys, ENVELOPE)) {
    if (keys.has('isCore')) return 'schemaNode';
    if (keys.has('agent') || keys.has('provider') || keys.has('turnStatus')) return 'chat';
    if (keys.has('status')) return 'task';
    return 'node';
  }
  if (hasAll(keys, SCHEMA_FIELD)) return 'schemaField';
  return null;
}

const BUILDERS = new Set([
  'buildNode',
  'buildTaskNode',
  'buildSchemaField',
  'buildSchemaNode',
  'buildChatNode'
]);

/** Count the full literals in one source text, by kind. */
export function countLiterals(source: string): Record<LiteralKind, number> {
  const counts: Record<LiteralKind, number> = {
    node: 0,
    task: 0,
    schemaNode: 0,
    schemaField: 0,
    chat: 0
  };
  const file = ts.createSourceFile('scan.ts', source, ts.ScriptTarget.Latest, true);

  const visit = (node: ts.Node) => {
    if (
      ts.isObjectLiteralExpression(node) &&
      !isAssignmentTarget(node) &&
      !isBuilderArgument(node)
    ) {
      const keys = new Set<string>();
      for (const prop of node.properties) {
        if (
          (ts.isPropertyAssignment(prop) ||
            ts.isShorthandPropertyAssignment(prop) ||
            ts.isMethodDeclaration(prop)) &&
          (ts.isIdentifier(prop.name) || ts.isStringLiteral(prop.name))
        ) {
          keys.add(prop.name.text);
        }
      }
      const kind = classifyKeys(keys);
      if (kind) counts[kind]++;
    }
    ts.forEachChild(node, visit);
  };
  visit(file);
  return counts;
}

/** `({ a, b } = x)` and `for ({ a } of xs)` destructure; they are not literals. */
function isAssignmentTarget(node: ts.ObjectLiteralExpression): boolean {
  const parent = node.parent;
  if (
    ts.isBinaryExpression(parent) &&
    parent.operatorToken.kind === ts.SyntaxKind.EqualsToken &&
    parent.left === node
  ) {
    return true;
  }
  return (
    (ts.isForOfStatement(parent) || ts.isForInStatement(parent)) && parent.initializer === node
  );
}

/** An argument to one of the builders states overrides, however many; it is not a hand-built literal. */
function isBuilderArgument(node: ts.ObjectLiteralExpression): boolean {
  const call = node.parent;
  return (
    ts.isCallExpression(call) &&
    call.arguments.includes(node) &&
    ts.isIdentifier(call.expression) &&
    BUILDERS.has(call.expression.text)
  );
}
