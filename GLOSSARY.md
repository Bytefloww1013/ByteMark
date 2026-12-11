# ByteMark

ByteMark reviews pull requests with a language model. It routes each PR by its labels, runs scans and posts the review. This glossary names its parts and the Rust review engine being planned for it.

## Language

### Parts

**ByteMark Action**:
The GitHub Action that this repo publishes. It routes a PR by label, runs the scans, starts a **review engine** and posts the review.
_Avoid_: PR bot, bot, wrapper

**Review engine**:
The program that runs the model loop for the **ByteMark Action**: it gives the model the PR and tools, and returns the findings. OpenCode is the review engine today.
_Avoid_: runtime, agent, backend

**Harness**:
The planned Rust **review engine**, built from a small kernel and plugins, that runs beside OpenCode in the **ByteMark Action**.
_Avoid_: Rust bot, engine (alone), agent harness
