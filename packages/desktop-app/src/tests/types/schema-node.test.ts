import { describe, expect, it } from 'vitest';
import { declaredFields, type SchemaNode } from '$lib/types/schema-node';
import { buildSchemaField } from '../helpers/builders';

describe('declaredFields', () => {
  it('lists the shipped fields, then the custom fields of a built-in type', () => {
    const schema = {
      fields: [buildSchemaField({ name: 'status', type: 'text' })],
      customFields: [buildSchemaField({ name: 'effort', type: 'text' })]
    } as SchemaNode;
    expect(declaredFields(schema).map((f) => f.name)).toEqual(['status', 'effort']);
  });

  it('is the shipped fields alone when the type has no custom fields, and empty for no schema', () => {
    expect(
      declaredFields({
        fields: [buildSchemaField({ name: 'a', type: 'text' })]
      } as SchemaNode).map((f) => f.name)
    ).toEqual(['a']);
    expect(declaredFields(null)).toEqual([]);
  });
});
