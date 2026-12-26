// Checkpoint mode dispatches before the ordinary import path. Register
// conflicts at the CLI boundary, only for modes present in this build.
pub fn conflicts(command: clap::Command) -> clap::Command {
    let has_mapping = command
        .get_arguments()
        .any(|arg| arg.get_id() == "map_header");
    command.mut_args(|arg| {
        // A conflicting required argument can waive clap's requires check,
        // so resume must also conflict directly.
        if has_mapping && (arg.get_id() == "commit_rows" || arg.get_id() == "resume") {
            arg.conflicts_with("map_header")
        } else {
            arg
        }
    })
}

#[test]
fn optional_modes_conflict_only_when_registered() {
    use clap::{Arg, ArgAction, Command, error::ErrorKind};
    let base = Command::new("load").arg(Arg::new("threads").long("threads"));
    let checkpoint = base
        .clone()
        .arg(Arg::new("commit_rows").long("commit-rows"))
        .arg(Arg::new("resume").long("resume").requires("commit_rows"));
    let combined = checkpoint.clone().arg(
        Arg::new("map_header")
            .long("map-header")
            .action(ArgAction::SetTrue),
    );
    for command in [base, checkpoint.clone(), combined.clone()] {
        conflicts(command).debug_assert();
    }
    for command in [checkpoint, combined.clone()] {
        for args in [
            vec!["load", "--commit-rows", "2", "--threads=4"],
            vec!["load", "--threads", "4", "--commit-rows=2", "--resume=id"],
            vec!["load", "--resume", "id", "--commit-rows=2", "--threads=2"],
        ] {
            conflicts(command.clone())
                .try_get_matches_from(args)
                .unwrap();
        }
        for (args, kind) in [
            (
                vec!["load", "--threads=4", "--threads", "4"],
                ErrorKind::ArgumentConflict,
            ),
            (
                vec!["load", "--resume=id", "--threads=4"],
                ErrorKind::MissingRequiredArgument,
            ),
        ] {
            let err = conflicts(command.clone())
                .try_get_matches_from(args)
                .unwrap_err();
            assert_eq!(err.kind(), kind);
        }
    }
    for args in [
        ["load", "--map-header", "--commit-rows=2"],
        ["load", "--commit-rows=2", "--map-header"],
    ] {
        assert_eq!(
            conflicts(combined.clone())
                .try_get_matches_from(args)
                .unwrap_err()
                .kind(),
            ErrorKind::ArgumentConflict
        );
    }
    for args in [
        ["load", "--map-header", "--threads=4"],
        ["load", "--threads=2", "--map-header"],
        ["load", "--resume=id", "--commit-rows=2"],
    ] {
        conflicts(combined.clone())
            .try_get_matches_from(args)
            .unwrap();
    }
}
