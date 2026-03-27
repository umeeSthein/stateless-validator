from .cli import parse_args
from .runner import run_analysis, run_merge_covers

args = parse_args()
if args.command == "analyze":
    run_analysis(args)
elif args.command == "merge-covers":
    run_merge_covers(args)
