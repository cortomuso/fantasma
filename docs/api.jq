# Writes the API reference page from api/openapi.json.
def flat: gsub("\\s*\n\\s*"; " ") | gsub("\\|"; "\\|");
def kind:
  if type != "object" then "any"
  elif has("$ref") then ."$ref" | sub(".*/"; "") | "[\(.)](#\(ascii_downcase))"
  elif has("const") then "`\(.const | tojson)`"
  elif has("enum") then .enum | map("`\(tojson)`") | join(", ")
  elif has("allOf") then .allOf | map(kind) | join(" and ")
  elif .oneOf // .anyOf then .oneOf // .anyOf | map(kind) | join(" or ")
  elif (.type | type) == "array" then . as $schema | .type | map(. as $type | $schema | .type = $type | kind) | join(" or ")
  elif .type == "null" then "null"
  elif .type == "array" then "list of " + (.items | kind)
  elif .type == "object" and (.additionalProperties | type) == "object" then "map of " + (.additionalProperties | kind)
  else (.type // "any") + (if .format then " (\(.format))" else "" end)
  end;
def optional: if . then "" else " (optional)" end;
def fields:
  if .allOf then .allOf[] | select(.properties) | fields
  elif .properties then
    . as $schema | "| Field | Type | |", "| --- | --- | --- |",
    (.properties | to_entries[]
      | "| `\(.key)`\(.key | IN($schema.required[]?) | optional) | \(.value | kind) | \(.value.description // "" | flat) |")
  else kind
  end;
def bodies: [(.content // {}) | to_entries[] | if .value.schema then .value.schema | kind else "`\(.key)`" end] | unique | join(" or ");
def needs:
  if has("registration_access_token") then "Needs the `registration_access_token` of the app."
  elif .bearer == [] then "Needs an access token."
  else "Needs an access token with `\(.bearer | join(" "))`."
  end;
. as $doc
| "# API reference", "",
  "Paths start at the address of the server. Your own server describes its version of the API at `/openapi.json`.",
  "",
  "An error of the API is a [Problem](#problem), in `application/problem+json`. The [limits](sign-in.md#when-fantasma-says-to-wait) can answer 429 to any request.",
  ([.paths[][].tags[0]] | unique
    # What an app calls comes before what only the pages of Fantasma and its operator call.
    | sort_by(IN("auth", "meta", "ops"))[] as $tag
    | "", "## \($tag)",
      ($doc.paths | to_entries[] | .key as $path | .value | to_entries[] | .key as $method | .value
        | select(.tags[0] == $tag)
        | "", "### \($method | ascii_upcase) `\($path)`",
          "", (.summary | flat),
          (.description // empty | "", flat),
          (.security[]? | "", needs),
          (select(.parameters) | "", "| Parameter | Type | |", "| --- | --- | --- |",
            (.parameters[] | "| `\(.name)`\(.required | optional) | \(.schema | kind) | \(.description // "" | flat) |")),
          (.requestBody // empty | "", "Send \(bodies)."),
          "", "| Status | | Body |", "| --- | --- | --- |",
          (.responses | to_entries[] | "| \(.key) | \(.value.description | flat) | \(.value | bodies) |"))),
  "", "## Schemas",
  (.components.schemas | to_entries[]
    | "", "### \(.key)", "", (.value.description // empty | flat, ""), (.value | fields))
