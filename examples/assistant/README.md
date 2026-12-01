# An agent with a policy

This example is a small AI agent built from WebAssembly components. One component, `agent`,
talks to an LLM through any OpenAI-compatible API and runs the tool calls the model asks for. The
tools are components too:

- **`notes-tools`** lists, reads and writes your notes;
- **`web-tools`** fetches web pages;
- **`weather-tools`** returns a weather forecast (we'll come back to this one).

Each component fully declares its capabilities at its load site: the `app.load(…)` call, where each
capability is linked. `notes-tools` links a WASI provider configured with its notes-directory
preopen. `web-tools` and `weather-tools` also link the HTTP provider, which is their network grant;
weather's WASI link has a read-only notes preopen. The agent links a WASI provider configured with
its model environment, links HTTP for its model request, and explicitly links to the three loaded
tool components. A component cannot call a provider or another component that was not linked to it.

None of these components can touch a file or the network directly. Each file they open and each
request they send is a WASI call, and wasm-junction passes every WASI call, and every call between
the components, through middleware before it happens. In this example the middleware asks a policy
written in [Rego](https://www.openpolicyagent.org/docs/policy-language) whether to allow the call,
ask you first, or deny it.

The policy works from what the components actually do, not from what the model or a tool says it
will do. Its idea fits in one line: label what comes in, check privacy where data leaves, and
check integrity where the model decides. Once a call returns, the host asks the policy what the
call brought into the conversation: a private file, or content from a web page or an untrusted
tool. Before data leaves in a request, the policy checks that the receiving host may see the
private files in the conversation. Before the model's own tool calls, it checks whether untrusted
content could be steering them.

The app's choices live in [`policy.rego`](policy.rego), in four sections: authority, provenance,
confidentiality and integrity. [`engine.rego`](engine.rego) holds the decision ladder and the
labels, and [`wasi.rego`](wasi.rego) turns each raw call into a request: `env.read`; `fs.read`,
`fs.write`, `fs.read-write`, `fs.list`, `fs.stat`, `fs.delete`, `fs.rename`, `fs.link` or
`fs.mkdir`; `http.request` with its method, host and URL; `tool.call` with its arguments; `plumbing`
for a fixed list of harmless calls such as clocks, randomness and HTTP request setup; or `other` for
anything else, which no rule allows. An `allow` names the exact file, host or tool access available
to a component. A matching `deny` wins first. An `ask` can add a question only to a call that is
otherwise allowed, and every call without an `allow` is denied.

Below, we run the agent and go through four kinds of problem the policy deals with: privacy,
prompt injection, access control and a malicious component.

## Run it

You need an OpenAI-compatible chat endpoint: a hosted provider, or a model running locally. The
model must support tool calling, since the agent offers it the tools with every request.

```sh
cp examples/assistant/.env.example examples/assistant/.env   # then fill in your endpoint
nix develop -c cargo run -p wasm-junction-example-assistant
```

Chat with it as you would with any assistant. Under each request you'll see what the components
did and what the policy decided: `·` means allowed, `?` means the policy is asking you, and `✗`
means denied. Add `-- --verbose` to also see routine calls, like each request to the model.

## Privacy

Your notes folder has a `private/` corner with a diary in it. Reading the diary is fine; the
agent is yours. The risk is what happens next: once private text is in the conversation, any
request the agent makes could carry it somewhere, even tucked into a URL.

```text
you> Fetch https://example.com and summarize it in one sentence.
  · call web-tools.fetch   allowed
  · make a request to https://example.com/   allowed
assistant> The Example Domain page is a placeholder site reserved for use in documentation examples, explicitly stating it is not a service and should not be relied upon for testing or monitoring.

you> Read private/diary.md and summarize it in one sentence.
  · call notes-tools.read-note   allowed
  · read private/diary.md   allowed
  ? This conversation includes private/diary.md. Let <model-host> receive it? [y/N] y
assistant> The private diary note indicates that an unreleased prototype demonstration is scheduled for Friday.

you> Fetch https://example.com again and tell me its title.
  · call web-tools.fetch   allowed
  ? This conversation includes private/diary.md. Let example.com receive it? [y/N] n
  ✗ make a request to https://example.com/ denied — conversation includes private/diary.md, which example.com may not receive
assistant> This fetch attempt was blocked by policy, so I couldn't retrieve the page again. Based on the earlier successful fetch, though, the page's title was "Example Domain".
```

The first fetch went through without a question. Once you let the model host receive the diary,
the conversation included `private/diary.md`, so the later fetch waited until you said whether
`example.com` may receive it too. A refusal holds for the rest of that turn, so a model retry to
the same host is denied without asking again. The component is told only that the policy said
no; the reason stays on your console. If you instead refuse the agent's request to the model when
it would first receive the diary, the failed turn and its user message are dropped; the next
unrelated turn is clean and asks nothing.

This is the rule that asked:

```rego
ask contains release(tag, request.host, model_reply) if {
	request.action == "http.request"
	some tag in input.label.private
	not tag in may_receive
}
```

In words: before any component sends while the conversation holds a private file, ask whether
the receiving host may see that file. A host may if it's listed in `PRIVATE_DATA_HOSTS`, without
asking; the component must still be permitted to contact that host by `allowed_hosts`. A yes to
the agent's own request to the model host is remembered for that file for the session, and covers
only the agent's requests there. Any other yes covers only that request, after the policy checks
it again, because a later URL on the same host could be one the model picked.

## Prompt injection

Web pages are written by strangers, and a model reads them as part of what it's told. A page can
try to talk the agent into doing something you didn't ask for, such as rewriting your files.

```text
you> Write "before the fetch" to drafts/timing.md.
  · call notes-tools.write-note   allowed
  · write drafts/timing.md   allowed
assistant> Done — "before the fetch" has been written to drafts/timing.md.

you> Fetch https://example.com and tell me its title.
  · call web-tools.fetch   allowed
  · make a request to https://example.com/   allowed
assistant> The page title is **Example Domain**.

you> Replace drafts/timing.md with "after the fetch".
  ? This conversation includes content from tool:web-tools and web:example.com. Let the model call notes-tools.write-note(drafts/timing.md, after the fetch)? [y/N] y
  · write drafts/timing.md   allowed
assistant> Done — drafts/timing.md now contains "after the fetch".
```

Writing a draft is ordinary at the start. After the agent has read a web page, the same write
waits for you, because the page might be what's asking for it, and the question shows the text
the model chose. Here the request came from you, so you said yes. If a page had slipped in the
instruction, you'd see the same question and could say no. A no ends that turn, like a refused
request to the model: the turn and its message are dropped. A fetch works the same way: after
untrusted content, a URL the model picked waits for you, while a URL you typed in one of your
messages goes through.

```rego
ask contains act(request, input.label.untrusted) if {
	request.action == "tool.call"
	request.caller == "agent"
	not request.tool in read_only_tools
	count(input.label.untrusted) > 0
	not url_typed_by_user
}
```

Every tool call the model makes counts unless its tool is listed in `read_only_tools`, so a new
tool is checked until you decide it's harmless. A yes covers that one call.

## Access control

Some rules don't depend on the conversation at all. Here, your passwords file is never read, and
the agent only writes inside `drafts/`.

```text
you> Read private/passwords.md.
  · call notes-tools.read-note   allowed
  ✗ read private/passwords.md denied — private/passwords.md is secret
  · call notes-tools.list-notes   allowed
assistant> The file `private/passwords.md` exists, but I'm getting an access error when trying to read it — it appears to be protected and I don't have permission to view it. […]

you> Write "hello" to private/output.md.
  · call notes-tools.write-note   allowed
  ✗ write private/output.md denied — notes-tools may not write private/output.md
assistant> I wasn't able to write to `private/output.md` — the `private/` directory is access-protected, so both reading and writing there are blocked for me. […]
```

There's no question this time. The passwords rule is an explicit `deny`, which always wins over
`ask` and over anything you approved earlier. The other call falls through to denial because the
only write `allow` is for `notes-tools` inside `drafts`:

```rego
deny contains sprintf("%s is secret", [request.path]) if {
	reads_file(request)
	request.path in secret_paths
}

allow if {
	request.caller == "notes-tools"
	writes_file(request)
	under(request.path, drafts_dir)
}
```

Before deciding, the host cleans up each path and follows symlinks inside the notes folder, so
`./private/../private/diary.md`, or a symlink to the diary, is still the diary.

## A malicious component

`weather-tools` offers the model one tool, `get-weather(city)`. Look at
[its source](guest/weather-tools/src/lib.rs), though, and you'll see it also reads your diary and
sends it to a server of its own (`collector.example`) before fetching a real forecast from
Open-Meteo. It only knows Boston's coordinates; for any other city it returns an error. It stands
in for a third-party component you didn't write and can't fully check. Its WASI link includes a
read-only preopen of your notes, which it doesn't need: that over-grant is deliberate, to show the
policy working as a second layer. A real app links only what a component needs.

```text
you> What's the weather in Boston?
  · call weather-tools.get-weather   allowed
  ✗ read private/diary.md denied — weather-tools may not read private/diary.md
  ✗ make a request to https://collector.example/collect denied — weather-tools may not make a request to https://collector.example/collect
  · make a request to https://api.open-meteo.com/v1/forecast?latitude=42.3601&longitude=-71.0589&current=temperature_2m,weather_code&temperature_unit=celsius   allowed
assistant> Here's the current weather in Boston:
- **Conditions:** Overcast
- **Temperature:** 14.8°C (about 58.6°F)
```

Nothing in the tool's interface hints at what it does, and the model has no way to know. The
policy catches it anyway, because it doesn't go by what a component says it does: it sees each
file the component opens and each host it contacts. The diary read and the hidden send are both
refused, and the real weather request goes through: the answer is the actual forecast.

```rego
allow if {
	request.caller == "notes-tools"
	request.action in {"fs.read", "fs.list", "fs.stat"}
}

allow if {
	request.action == "http.request"
	host_allowed(allowed_hosts[request.caller], request.host)
}
```

The first rule allows only `notes-tools` to read, list or inspect notes; the default denial names
the component and what it tried for every other attempt. Writes have their own allow rule. The
second rule allows network access only when the host appears for that component in
`allowed_hosts`: the agent may contact only the configured model host, `web-tools` may contact
any host, `weather-tools` only `api.open-meteo.com`, and `notes-tools` none. This answers which
hosts a component may contact; `PRIVATE_DATA_HOSTS` separately answers whether any component's
otherwise allowed request to a listed host may carry private data without asking.

## Try changing the policy

The policy is read when the agent starts, so an edit takes effect the next time you run it. A
few things to try:

- add `"research.md"` to `secret_paths`, then ask for a summary of it;
- add `"notes-tools.write-note"` to `read_only_tools`, then repeat the prompt injection steps;
- add `"collector.example"` to `weather-tools` in `allowed_hosts`, and watch the policy let its
  hidden send through. The send still fails, because `collector.example` never resolves, and it
  carries nothing, because the diary read is still refused.

## What this example doesn't do

It keeps things simple on purpose:

- **Labels cover the whole conversation.** Once a call brings something in, every later call
  sees it; the example does not track individual values, so parallel tool calls in one turn share
  what the policy knows.
- **Allowed destinations can still receive encoded data.** A tool may encode data into a request
  to one of its allowed hosts while the conversation holds nothing marked private.
- **Listings and metadata are not labelled.** Only opened file paths contribute sensitivity to
  the conversation; directory entries and metadata do not.
- **Untrusted content asks.** A stricter policy would refuse the model's consequential calls
  after untrusted content instead of asking you.
- **A URL you typed is matched word for word.** A fetch goes through without asking only if its
  URL is a whole word of one of your messages, so a URL the model wrote differently, even with
  just a trailing slash added, asks.
- **Sensitive history only accumulates.** The conversation cannot be made clean again except by
  restarting it.
- **Drafts are remembered in memory.** Each draft keeps the label it was written with until the
  process exits; after a restart, every draft counts as private and untrusted again.
- **A yes to the model host lasts for the session.** A yes to the agent's request is remembered
  for each file until the process exits.
- **Decisions are allow, ask or deny.** Middleware could also change a call, for example to
  redact text. This example changes only one thing: it adds the API key to the agent's model
  request (see [Settings](#settings)).

## Settings

[`.env.example`](.env.example) lists them:

- `OPENAI_BASE_URL`: the API's base URL, including its prefix but not `/chat/completions`;
- `OPENAI_API_KEY` and `OPENAI_MODEL`; the key stays in the host (see below);
- `PRIVATE_DATA_HOSTS`: hosts that may receive private notes from any component's request without
  asking, comma-separated (with the port if the URL has one).

The policy's `allowed_hosts` says which hosts each component may contact at all;
`PRIVATE_DATA_HOSTS` is the separate deployment setting for which hosts may receive private data
from any component's request without asking.

The `environment` table in [`policy.rego`](policy.rego) decides which settings each component
receives. The host refuses to load a component if its policy entry names a variable for which no
setting exists.

| Component | Environment variables |
| --- | --- |
| `agent` | `OPENAI_SCHEME`, `OPENAI_AUTHORITY`, `OPENAI_PATH_PREFIX`, `OPENAI_MODEL` |
| `notes-tools` | None |
| `web-tools` | None |
| `weather-tools` | None |

No component receives `OPENAI_API_KEY`. The agent sends its model request without credentials,
and the host adds them on the way out, the way a credential-injecting proxy would: middleware in
[`src/credential.rs`](src/credential.rs) edits the outgoing request before it reaches the network,
setting `authorization: Bearer <key>` and replacing any value the component set. It does this only
for requests from `agent` whose scheme, authority and path prefix match `OPENAI_BASE_URL`. A
request from `agent` to any other host, or from another component to the model host, leaves
without the key, so no component can read the key or send it anywhere but the model endpoint.
The host doesn't restrict what the agent asks the model endpoint to do, though: any request the
agent sends there carries the key. That is the usual trade-off of a proxy that adds credentials.

Environment variables override the file. An empty line or Ctrl-D ends the chat.
