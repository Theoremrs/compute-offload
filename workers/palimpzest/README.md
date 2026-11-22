# Palimpzest / Abacus text filter

This worker installs Palimpzest 1.5.3 from commit
`807ed301c4d2457ef304647e6095184556bd1e83`. It verifies the installed Git
revision before advertising the worker protocol. Its Python environment is
separate from LOTUS and pins the compatible dependency set in `uv.lock`.

From the repository root, install the worker into a separate Python 3.12 environment.

```sh
UV_PROJECT_ENVIRONMENT=/absolute/path/palimpzest-env \
  uv sync --locked --project workers/palimpzest --python 3.12
```

Use that environment's Python and this directory's `worker.py` as the
worker command. Each process executes one text-only `semantic_filter`.
Supply two to eight distinct host-approved model aliases. With a third or
later alias, the final one serves as the judge, and the other aliases
compete. With two aliases the final candidate also serves as judge, and the
result exposes that overlap.

The worker initializes the pinned library with an inactive stock model
catalog. The host supplies the executable model routes and holds the
provider credentials.

The worker calls Palimpzest's real `optimize_and_run` on the authorized
rows. It samples up to four rows from alternating positions, compares
candidate filter decisions against the judge, and executes the selected
plan on the full input. The result includes the measured sample counts,
judge agreement, token usage, wall time, the selected model and plan, and
identities of the rows eligible for optimizer sampling. Host receipts
account for inference separately. Judge agreement is scoped to the sampled
labels.

The adapter uses plain text chat and requires one complete answer with a
terminal `TRUE` or `FALSE`. An incomplete response, a malformed answer, or a
host inference failure fails the whole fragment. Worker output preserves
host row identities and input order. Other operators and provider features
require their own qualification.

Run the process tests with the locked interpreter.

```sh
/absolute/path/palimpzest-env/bin/python -B \
  -m unittest discover -s workers/palimpzest -v
```

The tests execute the pinned engine with controlled host inference. They
cover measured selection between two candidates, correct decisions on rows
withheld from optimizer sampling, and outage and malformed-answer failures.
