# Keeps the operations under /v1 and the schemas they reach.
def refs: [.. | objects | ."$ref"? // empty | ltrimstr("#/components/schemas/")];
.components.schemas as $all
| def grow: . as $kept | ($kept + map($all[.] | refs[]) | unique) | if . == $kept then . else grow end;
  .paths |= with_entries(select(.key | startswith("/v1/")))
| (.paths | refs | unique | grow) as $kept
| .components.schemas |= with_entries(select(.key | IN($kept[])))
# A union of null and one schema is that schema: each such field is optional already.
| walk(if type == "object" and (.oneOf | type) == "array" and (.oneOf | length == 2 and any(.type? == "null"))
    then (.oneOf - [{ type: "null" }])[0] as $schema | del(.oneOf) + $schema else . end)
