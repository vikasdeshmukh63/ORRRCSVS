//! Deterministic message routing and multi-agent anti-loop communication enforcement (Section 4).

use agent_storage::ActorId;
use serde::{Deserialize, Serialize};

use crate::error::{QueueError, QueueResult};
use crate::schema::{Envelope, MessagePriority, MessageType, QueueName};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutingPolicy {
    pub max_delegation_depth: u8,
    pub max_conversation_hops: u32,
}

impl Default for RoutingPolicy {
    fn default() -> Self {
        Self {
            max_delegation_depth: 4,
            max_conversation_hops: 64,
        }
    }
}

/// Validates multi-agent communication rules (Section 4) and resolves the canonical destination queue.
#[derive(Clone, Debug, Default)]
pub struct MessageRouter {
    policy: RoutingPolicy,
}

impl MessageRouter {
    pub fn new(policy: RoutingPolicy) -> Self {
        Self { policy }
    }

    pub fn policy(&self) -> &RoutingPolicy {
        &self.policy
    }

    /// Checks delegation depth, self-delegation, circular agent chains, and conversation hop budgets.
    pub fn enforce_communication_rules(&self, env: &Envelope) -> QueueResult<()> {
        if env.hop_count > self.policy.max_conversation_hops {
            return Err(QueueError::MaxConversationHopsExceeded {
                hops: env.hop_count,
                max_hops: self.policy.max_conversation_hops,
            });
        }

        if env.message_type.is_delegation() {
            if env.delegation_depth > self.policy.max_delegation_depth {
                return Err(QueueError::MaxDelegationDepthExceeded {
                    depth: env.delegation_depth,
                    max_depth: self.policy.max_delegation_depth,
                });
            }

            if let (Some(sender_agent), Some(target_agent)) =
                (env.sender_id.agent_id(), env.receiver_id.agent_id())
            {
                if sender_agent == target_agent {
                    return Err(QueueError::SelfDelegation {
                        agent: sender_agent.to_owned(),
                    });
                }
            }

            if let Some(target_agent) = env.receiver_id.agent_id() {
                if env.ancestor_agents.iter().any(|anc| anc == target_agent) {
                    return Err(QueueError::CircularDelegation {
                        target_agent: target_agent.to_owned(),
                        chain: env.ancestor_agents.clone(),
                    });
                }
            }
        }

        Ok(())
    }

    /// Computes the destination queue for an envelope leaving `Incoming` or `AgentOutbox`.
    pub fn resolve_destination(&self, env: &Envelope, now_ms: i64) -> QueueResult<QueueName> {
        self.enforce_communication_rules(env)?;

        // Urgent cancellations and emergency control signals always preempt via PriorityExpress.
        if env.message_type == MessageType::TaskCancelled
            || (env.priority == MessagePriority::Urgent
                && matches!(env.message_type, MessageType::SystemEvent | MessageType::Heartbeat))
        {
            return Ok(QueueName::PriorityExpress);
        }

        let target = match (&env.message_type, &env.receiver_id) {
            (MessageType::ApprovalRequest, _) => QueueName::Approval,
            (MessageType::ToolRequest, _) => QueueName::ToolExecution,
            (_, ActorId::Agent(agent_id)) => QueueName::AgentInbox(agent_id.clone()),
            (MessageType::TaskRequest | MessageType::WorkflowTrigger, ActorId::Orchestrator) => {
                QueueName::TaskExecution
            }
            (_, ActorId::Orchestrator) => QueueName::Incoming,
            _ => env.original_queue.clone(),
        };

        if env.available_at_ms > now_ms {
            Ok(QueueName::Scheduled)
        } else {
            Ok(target)
        }
    }
}
