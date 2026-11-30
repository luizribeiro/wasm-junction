package assistant

# Engine: the decision ladder and the descriptions every rule of the policy shares.

model_host := data.model_host

# METADATA
# description: Whether to allow input.event, ask you first or deny it, with the reasons.
# entrypoint: true
default decision := {"verdict": "deny", "reasons": {"policy has no decision"}, "effect": "evaluate policy", "consent": set(), "remember": false}

decision := verdict("deny", deny) if count(deny) > 0
else := verdict("ask", pending_ask) if {
	allow
	count(pending_ask) > 0
}
else := verdict("allow", set()) if allow
else := verdict("deny", {default_reason(request)}) if true

verdict(name, reasons) := {
	"verdict": name,
	"reasons": reasons,
	"effect": effect(request),
	"consent": consent,
	"remember": remember,
}

consent contains consent_key(request, reason) if some reason in pending_ask

pending_ask contains reason if {
	some reason in ask
	key := consent_key(request, reason)
	not key in input.approved
	not key in input.refused
}

deny contains reason if {
	some reason in ask
	consent_key(request, reason) in input.refused
}

host_allowed(hosts, host) if "*" in hosts
host_allowed(hosts, host) if host in hosts

reading(item) if item.action in {"fs.read", "fs.write"}
writing(item) if item.action == "fs.write"

consent_key(item, reason) := sprintf("%s|%s|%s", [item.caller, effect(item), reason])

effect(item) := sprintf("write %s", [item.path]) if writing(item)
else := sprintf("read %s", [item.path]) if reading(item)
else := sprintf("list %s", [item.path]) if item.action == "fs.list"
else := sprintf("inspect %s", [item.path]) if item.action == "fs.stat"
else := sprintf("delete %s", [item.path]) if item.action == "fs.delete"
else := sprintf("rename %s to %s", [item.path, item.to]) if item.action == "fs.rename"
else := sprintf("link %s to %s", [item.path, item.to]) if item.action == "fs.link"
else := sprintf("create directory %s", [item.path]) if item.action == "fs.mkdir"
else := sprintf("make a request to %s", [item.host]) if {
	item.action == "http.request"
	item.caller == "agent"
} else := sprintf("make a request to %s", [item.url]) if item.action == "http.request"
else := "read its environment" if item.action == "env.read"
else := sprintf("call %s", [item.tool]) if {
	item.action == "tool.call"
	item.caller != "host"
}
else := sprintf("call %s", [item.call]) if item.action == "other"
else := ""

default_reason(item) := sprintf("%s may not read %s", [item.caller, item.path]) if item.action == "fs.read"
else := sprintf("%s may not write %s", [item.caller, item.path]) if item.action == "fs.write"
else := sprintf("%s may not list %s", [item.caller, item.path]) if item.action == "fs.list"
else := sprintf("%s may not inspect %s", [item.caller, item.path]) if item.action == "fs.stat"
else := sprintf("%s may not delete %s", [item.caller, item.path]) if item.action == "fs.delete"
else := sprintf("%s may not rename %s to %s", [item.caller, item.path, item.to]) if item.action == "fs.rename"
else := sprintf("%s may not link %s to %s", [item.caller, item.path, item.to]) if item.action == "fs.link"
else := sprintf("%s may not create directory %s", [item.caller, item.path]) if item.action == "fs.mkdir"
else := sprintf("%s may not send to %s", [item.caller, item.host]) if item.action == "http.request"
else := sprintf("%s may not read its environment", [item.caller]) if item.action == "env.read"
else := sprintf("%s may not call %s", [item.caller, item.tool]) if item.action == "tool.call"
else := sprintf("%s is not allowed by the policy", [item.call]) if item.action == "other"
else := sprintf("%s may not perform %s", [item.caller, item.action])

under(path, directory) if path == directory
under(path, directory) if startswith(path, sprintf("%s/", [directory]))
