#![no_std]
#![allow(dead_code)]

include!("sdk.rs");

struct Command<'a> {
    name: &'a str,
    args: &'a [&'a str],
}

impl<'a> Command<'a> {
    fn new(name: &'a str, args: &'a [&'a str]) -> Self {
        Self { name, args }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> i32 {
    print("basekernel WASM shell\n");

    let mut line = [0u8; 128];
    let mut byte = 0u8;

    loop {
        print("basekernel> ");
        let mut len = 0usize;

        loop {
            // SAFETY: `&mut byte` lives inside WASM linear memory.
            let n = unsafe { read(CAP_CONSOLE_OUT, 0, &raw mut byte, 1) };
            if n <= 0 {
                return 1;
            }
            match byte {
                b'\r' | b'\n' => break,
                0x7f | 0x08 => {
                    if len > 0 {
                        len -= 1;
                    }
                }
                _ => {
                    if len < line.len() {
                        line[len] = byte;
                        len += 1;
                    }
                }
            }
        }

        let Ok(text) = core::str::from_utf8(&line[..len]) else {
            print("invalid utf-8\n");
            continue;
        };

        let args = text.split_whitespace().collect::<Vec<&str>>();

        if args.is_empty() {
            continue;
        }

        let cmd = Command::new(args[0], &args[1..args.len()]);

        match cmd.name {
            "ping" => print("pong\n"),
            "echo" => {
                if cmd.args.is_empty() {
                    print("echo: no arguments\n");
                    continue;
                }
                for arg in cmd.args {
                    print(arg);
                    print(" ");
                }
                print("\n");
            }
            "ls" => {
                for entry in fs::read_dir("/").unwrap() {
                    if let Ok(entry) = entry {
                        print(entry.file_name());
                        if entry.file_type().is_dir() {
                            print("/");
                        }
                        print("\n");
                    }
                }
            }
            "run" => {
                if cmd.args.is_empty() {
                    print("run: no arguments\n");
                    continue;
                }

                let file_name = cmd.args[0] else {
                    continue;
                };

                match fs::File::open_exec(file_name) {
                    Ok(_) => print("\n"),
                    Err(_) => print("run: not executable\n"),
                }
            }
            "exit" => {
                print("bye\n");
                return 0;
            }
            _ => {
                print("unknown command: ");
                print(cmd.name);
                print("\n");
            }
        }
    }
}
