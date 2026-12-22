import { createInitialState, STANDARD_PROCESS, type Evidence, type TaskRecord } from '@process-flow/domain';
import { expect, it } from 'vitest';
import { acknowledgeWorkflowDraft } from './workflowDrafts';

const file = { id: 'f', kind: 'file' as const, title: 'Result', description: '', fileName: 'a.txt', size: 1 };
const recordWith = (evidence: Evidence): TaskRecord => ({ link: '', note: '', evidence: [evidence] });
const draft = recordWith({ ...file, base64: 'YQ==' });
const acknowledge = (saved: Evidence) =>
  acknowledgeWorkflowDraft(
    { goals: draft },
    { ...createInitialState(STANDARD_PROCESS), records: { goals: recordWith(saved) } },
    { type: 'updateRecord', taskId: 'goals', patch: { note: '' } },
  );

it('clears a draft once its attachment is stored and referenced by digest', () => {
  expect(acknowledge({ ...file, digest: 'abc' })).toEqual({});
});

it('keeps a draft whose attachment differs from the stored one', () => {
  expect(acknowledge({ ...file, id: 'other', digest: 'abc' })).toEqual({ goals: draft });
});
