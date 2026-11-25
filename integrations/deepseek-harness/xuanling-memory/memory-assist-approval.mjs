import { createHash } from 'node:crypto';

/**
 * The current turn's DSH ApprovalService supplies the one-time grant. The
 * control connection belongs to the host and is not installed as model tools.
 */
export async function settleMemoryProposal({ approval, agent, control, diff, decision, signal }) {
  const proposal = diff?.proposal;
  if (signal?.aborted) return { status: 'cancelled' };
  if (proposal?.status !== 'pending' || proposal.revision !== 1 ||
      proposal.scope?.type !== 'project' || typeof proposal.scope.project_id !== 'string' ||
      typeof proposal.proposal_id !== 'string' || typeof diff.after !== 'string' ||
      !['approve', 'reject'].includes(decision)) {
    return { status: 'invalid_proposal' };
  }
  if (typeof approval?.request !== 'function' || typeof control?.call !== 'function') {
    return { status: 'unavailable' };
  }

  // Capture the approved identity and diff before yielding to the UI.
  const { proposal_id, revision, target_record_id, target_revision, scope } = proposal;
  const reason = JSON.stringify({
    action: decision,
    namespace: proposal.namespace,
    project: scope.project_id,
    proposal_id,
    proposal_revision: revision,
    target_record_id,
    target_revision,
    old_value: diff.before,
    proposed_value: diff.after,
    evidence_kind: diff.evidence_kind,
    source_status: diff.source_status,
  });
  let outcome;
  try {
    outcome = await approval.request({ agent, toolName: 'XuanLing Memory review', reason, signal });
  } catch {
    return { status: signal?.aborted ? 'cancelled' : 'unavailable' };
  }
  if (signal?.aborted || outcome === 'cancelled') return { status: 'cancelled' };
  if (outcome !== 'allowed-once') {
    return { status: outcome === 'rejected' ? 'declined' : 'unavailable' };
  }
  const key = createHash('sha256').update(reason).digest('hex');
  const terminal = await control.call('memory_assist_review', {
    proposal_id,
    expected_proposal_revision: revision,
    decision,
    idempotency_key: `dsh-review-${key}`,
  }, { signal });
  return { status: 'settled', terminal };
}
