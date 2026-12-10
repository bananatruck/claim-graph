# Demo script (about 110 seconds)

Run from the repository root after `cargo build --release`, with `alias cg=./target/release/claim-graph`.
`demo.sh` in this folder runs the same commands in order (it opens the committed stores read-only and builds its own store under `out/`, which git ignores).
`demo.typescript` with `demo.timing` is a recording of it; replay it with `scriptreplay --timing submission/demo.timing submission/demo.typescript`.
The first submitted video (https://youtu.be/Fgfsx3Ew8Kw) is that recording rendered scene by scene, one screen per command, with captions; the captions below are the ones burned into it.
Since 2026-12-10 the project page shows a shorter narrated video instead (https://youtu.be/Am8j-1q16bU), which runs `ingest`, `explain`, `audit` and two `query` commands on the same sample.

## 0:00 The problem (8 s)

Caption: "Claim Graph reads an AI research agent's draft and its run log into one Relate graph, then finds the claims that rest on nothing."
Caption: "What follows is a real terminal capture. The draft and run log are synthetic, written by hand for the demo."

## 0:08 The persisted store (7 s)

Run: `ls -l store/claim-graph.rl store/messy.rl`
Caption: "The repository ships two persisted Relate stores, each a single .rl file that anyone can open read-only."

## 0:15 What is in the graph (12 s)

Run: `cg query --store store/claim-graph.rl "MATCH (n) UNWIND labels(n) AS label RETURN label, count(*) AS nodes ORDER BY label"`
Caption: claims are the checkable sentences of the draft, sources are the papers it cites, experiments and runs come from the run log, metrics are the numbers each run produced (the evidence), and figures are numbers as the text states them.

## 0:27 The relationships that carry the check (12 s)

Run: `cg query --store store/claim-graph.rl "MATCH ()-[r]->() RETURN type(r) AS relationship, count(*) AS edges ORDER BY relationship"`
Caption: a claim `CITES` a source or is `SUPPORTED_BY` an experiment or run, which `HAS_RUN` runs that `PRODUCED` metrics; a claim counts as supported only if a path reaches a completed run, or a source that the bibliography `LISTS`.

## 0:39 One file, one transaction (9 s)

Run: `mkdir -p out && cg ingest --replace --draft data/synthetic/draft.md --runs data/synthetic/runs.jsonl --store out/claim-graph.rl`
Caption: one command rebuilds the graph from the two input files in one Relate transaction, and warns that the draft cites a paper its bibliography does not list.

## 0:48 Unsupported claims (11 s)

Run: `cg unsupported --store out/claim-graph.rl`
Caption: 4 of 7 claims have no path to evidence; C3 cites nothing, C4's experiment has no runs, C6's run failed, and C7's source is missing from the bibliography.

## 0:59 Why, as paths (18 s)

Run: `cg explain --store out/claim-graph.rl --claim C4`
Caption: C4 points at experiment E2, which has no runs, so nothing supports it.
Run: `cg explain --store out/claim-graph.rl --claim C2`
Caption: C2 is supported through experiment E1 to three completed runs, and its 6.1 points is the difference between runs r-002 and r-001.

## 1:17 Where did this number come from (8 s)

Run: `cg trace --store out/claim-graph.rl --figure "71.3%"`
Caption: 71.3% is the success_rate that run r-002 produced, and the claim cites that run.

## 1:25 A messy draft (16 s)

Run: `cg audit --store store/messy.rl`
Caption: on the second committed store, audit reports 5 findings: two claims with no support, a citation missing from the bibliography, a claim resting on pilot E10, which E11 and then E12 replaced, and an abstract that says 74.2% while the run it cites measured 0.739.

## 1:41 Explore it yourself (9 s)

Run: `cg query --store store/messy.rl "MATCH p = (:Experiment)-[:SUPERSEDES*]->(:Experiment) RETURN [n IN nodes(p) | n.id] AS chain"`
Caption: any read-only Cypher works on the store; this query follows the `SUPERSEDES` chain between experiments to any depth.
