---
title: Compared with Slurm
description: When to use vramd instead of Slurm and which cluster features vramd intentionally omits.
---

vramd is for one machine where Slurm would be too much to run, and where an LLM
server should share the cards. Use Slurm if you need any of these, which vramd
does not have:

- more than one node, or MPI and job steps (`srun`)
- partitions, QOS, reservations, account hierarchies
- an accounting database and reports (`sacct`, `sreport`)
- batch scripts with `#SBATCH` directives, interactive shells on allocations
- changing a queued job, or holding, suspending and resuming one
- MIG or MPS, GPU types, generic resources
- prolog/epilog hooks, mail or signals before a time limit, node health checks
- a long record of production use on shared clusters
