# Apply one workspace replacement: remove the paths the target tree does not
# hold, clear the type collisions, then copy the staged tree in.
#
# The caller passes the workspace root and the staging directory, then one
# record per instruction: `absent <path>`, `directory <path>`, `file <path>`
# or `link <path> <target>`. Every path and link target arrives as its own
# argument, so none of them is evaluated as shell source.

set -eu

root=$1
incoming=$2
shift 2
cd "$root"

while [ "$#" -gt 0 ]; do
    operation=$1
    relative=$2
    shift 2

    case $operation in
    absent)
        # `rm -rf` follows symlinked ancestors. A workspace entry the target
        # tree deleted may now be a link the agent created; remove the link
        # itself rather than deleting through it.
        blocked=
        ancestor=$relative
        while :; do
            ancestor=$(dirname -- "$ancestor")
            [ "$ancestor" = "." ] && break
            if [ -L "$ancestor" ]; then
                rm -rf -- "$ancestor"
                blocked=1
                break
            fi
        done
        if [ -z "$blocked" ]; then
            rm -rf -- "$relative"
            parent=$(dirname -- "$relative")
            while [ "$parent" != "." ] && [ "$parent" != "/" ]; do
                rmdir -- "$parent" 2>/dev/null || true
                parent=$(dirname -- "$parent")
            done
        fi
        ;;
    directory)
        if [ -L "$relative" ] || { [ -e "$relative" ] && [ ! -d "$relative" ]; }; then
            rm -rf -- "$relative"
        fi
        mkdir -p -- "$relative"
        ;;
    file)
        rm -rf -- "$relative"
        mkdir -p -- "$(dirname -- "$relative")"
        ;;
    link)
        target=$1
        shift
        rm -rf -- "$relative"
        mkdir -p -- "$(dirname -- "$relative")"
        ln -s -- "$target" "$relative"
        ;;
    *)
        printf 'unknown replacement operation: %s\n' "$operation" >&2
        exit 1
        ;;
    esac
done

# Copy the staging directory's entries, not `incoming/.`: copying the
# directory itself would apply its mode and owner to the workspace root.
for entry in "$incoming"/* "$incoming"/.[!.]* "$incoming"/..?*; do
    if [ -e "$entry" ] || [ -L "$entry" ]; then
        cp -a -- "$entry" "$root/"
    fi
done

# An earlier attempt may have left its staging directory behind.
for stale in .litterbox-incoming-*; do
    if [ -e "$stale" ] || [ -L "$stale" ]; then
        rm -rf -- "$stale"
    fi
done
