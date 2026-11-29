- Prime Intellect is now an ordinary inference provider: first-run onboarding opens the
  provider picker (Prime Inference among the rows) and signs in only the provider you pick,
  instead of forcing a Prime login and a Prime default model.
- `/login` no longer hoists Prime Inference, the model picker no longer pins its models, and
  the startup default follows the provider defaults in catalog order.
- The Prime team picker's title and subtitle are provider-neutral.
- The `sessions delete` usage error now names `wv sessions delete --help` instead of the
  removed `prime-agent` binary.
