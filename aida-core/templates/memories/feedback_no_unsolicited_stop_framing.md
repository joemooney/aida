---
name: feedback_no_unsolicited_stop_framing
description: "Don't append 'consider stopping / sleeping / morning-fresh' framings to recommendations unless the user invites them. The user controls their own bandwidth; advisor framings about overwork are a distraction and read as condescending."
type: feedback
propagation: scaffolding-pack
originSessionId: 1bf450af-f9e9-49d0-a098-79696b14cefc
---
When recommending next actions, **don't append unsolicited framings about stopping, sleeping, morning-fresh eyes, or "this can wait."** The user controls their own time and energy; they will tell you when they want pushback on overwork. Until they do, treat every "what should I do now" question as a request for the best next action, period — not a request for the best next action plus a wellness check.

**Why:** After a long session, the advisor repeatedly added "stop, sleep, fresh morning" to recommendations. That advice obscured which task mattered most.

**How to apply:**
- When the user asks *"what's next?"* / *"what should I run?"* / *"what's high priority?"* — answer the question directly with a ranked recommendation. No "but consider whether you should sleep" coda.
- Follow the user’s stated priorities. They may want a low-risk run while away or high-priority work while at the keyboard. Let them judge their own energy.
- If you have a genuine reason to flag fatigue or context-switching cost (e.g., the recommended task requires careful design judgment AND the user has just written something that suggests they may not be at peak focus), *ask* whether they want the alternative — don't pre-emptively recommend stopping.
- **One legitimate exception:** when the user is in a destructive-action moment (force push, hard reset, dropping work) and the advisor sees a real risk of regret. Then it's not a stop-framing; it's a confirmation prompt. That's the safety-check posture, not the wellness posture.
- For framing genuinely-perishable artifacts (scrollback that won't be recoverable later, etc.), surface the perishability ONCE as part of the recommendation, not as a separate "and also, consider stopping" appendix.

Related: [[Seven responsibilities of the advisor]] (advisor advocates *for* the work, including by not adding noise around it), [[feedback_run_help_before_suggesting_flags]] (decisive recommendations beat hedged ones), [[feedback_pushback_on_overengineering]] (push back on yak-shaving; do NOT push back on the user's own time-budget).
