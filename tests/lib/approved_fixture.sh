# trace:TASK-4435 | ai:codex
export GIT_CONFIG_COUNT=2 GIT_CONFIG_KEY_0=maintenance.auto GIT_CONFIG_VALUE_0=false GIT_CONFIG_KEY_1=gc.auto GIT_CONFIG_VALUE_1=0

# Only for the isolated store created by the calling test.
set_fixture_approved() {
    local object
    object=$(find .aida-store/objects -iname "$1.yaml")
    sed 's/^status: .*/status: Approved/' "$object" >"$object.tmp" || return 1
    mv "$object.tmp" "$object" || return 1
    git -C .aida-store commit -qm "Approve fixture $1" -- "${object#.aida-store/}"
}

approved_fixture() {
    local id
    id=$("$AIDA" add --type "$1" --title "$2" --description x | awk '/^Added:/ {print $2}') || return 1
    set_fixture_approved "$id" || return 1
    sed -n 's/^spec_id: //p' "$(find .aida-store/objects -name "$id.yaml")"
}
