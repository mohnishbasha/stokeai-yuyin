# Engine bake-off results: gha-ubuntu-x86-4vcpu

- Date (UTC): 2026-12-02T05:57:28Z
- Machine: x86_64 (Linux), CPU model AMD EPYC 7763 64-Core Processor, cgroup CPU limit 4, os.cpu_count 4
- Engine runtime: sherpa-onnx 1.13.8
- RTF is synthesis time divided by audio duration (lower is better). TTFA is time to the first audio callback for one segment of about 60 characters. Peak RSS is per process, one model loaded.

| Candidate | Voice | Lang | Threads | Load s | TTFA ms | RTF | RTF spread % | Peak RSS MiB | Chunked inside segment |
|---|---|---|---|---|---|---|---|---|---|
| kokoro-v1.0-fp32 | af_heart | en-US | 1 | 1.36 | 2918 | 0.9007 | 0.6 | 685 | no |
| kokoro-v1.0-fp32 | af_heart | en-US | 4 | 1.40 | 1663 | 0.5097 | 0.7 | 686 | no |
| kokoro-v1.0-fp32 | hf_alpha | en-IN | 1 | 1.36 | 3448 | 0.8794 | 1.2 | 685 | no |
| kokoro-v1.0-fp32 | hf_alpha | en-IN | 4 | 1.40 | 1996 | 0.5008 | 0.8 | 686 | no |
| kokoro-v1.0-fp32 | hf_alpha | hi | 1 | 1.36 | 4165 | 0.879 | 1.1 | 848 | no |
| kokoro-v1.0-fp32 | hf_alpha | hi | 4 | 1.40 | 2417 | 0.4921 | 1.0 | 844 | no |
| kokoro-v1.0-int8 | af_heart | en-US | 1 | 1.22 | 4578 | 1.4303 | 0.8 | 502 | no |
| kokoro-v1.0-int8 | af_heart | en-US | 4 | 1.27 | 4392 | 1.3296 | 0.5 | 503 | no |
| kokoro-v1.0-int8 | hf_alpha | en-IN | 1 | 1.22 | 5472 | 1.43 | 0.3 | 502 | no |
| kokoro-v1.0-int8 | hf_alpha | en-IN | 4 | 1.27 | 5234 | 1.3008 | 0.7 | 503 | no |
| kokoro-v1.0-int8 | hf_alpha | hi | 1 | 1.22 | 6616 | 1.411 | 7.6 | 677 | no |
| kokoro-v1.0-int8 | hf_alpha | hi | 4 | 1.24 | 6103 | 1.2528 | 0.9 | 678 | no |
| matcha-icefall-en_US-ljspeech | matcha-ljspeech | en-US | 1 | 1.48 | 355 | 0.0887 | 1.0 | 264 | no |
| matcha-icefall-en_US-ljspeech | matcha-ljspeech | en-US | 4 | 1.51 | 304 | 0.0651 | 1.9 | 272 | no |
| piper-en_US-lessac-medium | en_US-lessac-medium | en-US | 1 | 0.78 | 327 | 0.1031 | 3.1 | 329 | no |
| piper-en_US-lessac-medium | en_US-lessac-medium | en-US | 4 | 0.80 | 205 | 0.0616 | 6.7 | 280 | no |
| piper-en_US-ljspeech-medium | en_US-ljspeech-medium | en-US | 1 | 1.23 | 372 | 0.1047 | 3.1 | 353 | no |
| piper-en_US-ljspeech-medium | en_US-ljspeech-medium | en-US | 4 | 1.27 | 227 | 0.0614 | 3.4 | 351 | no |
| piper-hi_IN-pratham-medium | hi_IN-pratham-medium | en-IN | 1 | 0.82 | 383 | 0.0994 | 1.2 | 342 | no |
| piper-hi_IN-pratham-medium | hi_IN-pratham-medium | en-IN | 4 | 0.85 | 233 | 0.0592 | 1.9 | 370 | no |
| piper-hi_IN-pratham-medium | hi_IN-pratham-medium | hi | 1 | 0.82 | 396 | 0.1058 | 1.6 | 342 | no |
| piper-hi_IN-pratham-medium | hi_IN-pratham-medium | hi | 4 | 0.85 | 254 | 0.0606 | 4.3 | 370 | no |
| piper-hi_IN-priyamvada-medium | hi_IN-priyamvada-medium | en-IN | 1 | 0.84 | 458 | 0.0962 | 3.3 | 412 | no |
| piper-hi_IN-priyamvada-medium | hi_IN-priyamvada-medium | en-IN | 4 | 0.85 | 277 | 0.0574 | 3.3 | 387 | no |
| piper-hi_IN-priyamvada-medium | hi_IN-priyamvada-medium | hi | 1 | 0.84 | 470 | 0.1006 | 3.6 | 412 | no |
| piper-hi_IN-priyamvada-medium | hi_IN-priyamvada-medium | hi | 4 | 0.85 | 300 | 0.0581 | 1.0 | 387 | no |
| piper-hi_IN-rohan-medium | hi_IN-rohan-medium | en-IN | 1 | 0.80 | 487 | 0.1143 | 2.9 | 363 | no |
| piper-hi_IN-rohan-medium | hi_IN-rohan-medium | en-IN | 4 | 0.80 | 280 | 0.0679 | 2.1 | 396 | no |
| piper-hi_IN-rohan-medium | hi_IN-rohan-medium | hi | 1 | 0.80 | 488 | 0.112 | 2.9 | 363 | no |
| piper-hi_IN-rohan-medium | hi_IN-rohan-medium | hi | 4 | 0.80 | 297 | 0.0651 | 2.8 | 396 | no |
