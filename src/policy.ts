import type { Config, Policy, ProposalDraft } from './types.ts';

/** A handler's own doubt always wins over an "auto" policy. */
export function decidePolicy(draft: ProposalDraft, config: Config): Policy {
  if (draft.needsApproval === true) return 'ask';
  return config.policy[draft.kind];
}
