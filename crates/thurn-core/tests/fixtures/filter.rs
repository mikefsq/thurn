// Stand-in for the native filter executables. Invoke only in a disposable profile.
use std::{env, fs, path::Path, process::exit};

fn main() {
    let args: Vec<_> = env::args().skip(1).collect();
    let path = args.last().unwrap();
    let sample = fs::read_to_string(path).unwrap();
    if args[0] == "-d" {
        assert!(Path::new(&args[1]).is_dir());
        assert_eq!(args[3], "-I");
        match args[2].as_str() {
            "-T" => {
                println!("H 0.05");
                exit(1)
            }
            "-Sn" => return,
            _ => exit(3),
        }
    }
    assert!(!args.iter().any(|s| s == "--fdpass"));
    match sample.as_str() {
        "clean" => println!("{path}: OK"),
        "infected" => {
            println!("{path}: Test FOUND");
            exit(1)
        }
        "wrong file" => println!("other: OK"),
        _ => exit(2),
    }
}
