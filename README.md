# Doozip

같은 내용을 한 번만 저장하고 모든 코어로 압축·해제하는 Windows용 압축 프로그램입니다. `doozip.exe` 파일 하나로 탐색기 오른쪽 버튼 메뉴와 명령 창에서 씁니다. 확장자는 `.doz`입니다.

## 특징

- **블록 병렬 압축:** zstd(빠름)와 LZMA2(작음)를 블록 단위로 나눠 모든 코어에서 압축하고, 풀 때도 블록마다 따로 풉니다.
- **중복 제거:** 파일을 내용 기반 조각(FastCDC, 평균 64KB)으로 나누고 BLAKE3로 비교해 같은 조각은 한 번만 저장합니다.
- **실행 파일 필터:** x86 실행 파일(ELF, PE)에는 CALL/JMP 주소 변환(BCJ)을 적용합니다.
- **암호:** Argon2id와 XChaCha20-Poly1305로 내용과 파일 목록을 함께 암호화합니다.
- **분할 압축:** `이름.doz.001`, `.002`…로 나눠 저장합니다.
- **다른 형식 풀기:** ZIP(AES 암호, Zstandard 포함), 7Z(암호 포함), RAR(RAR4·RAR5, 암호·분할 포함), ALZ, EGG(암호·분할 포함), TAR, TGZ, TXZ, TZST, TBZ2, GZ, XZ, ZST, BZ2, 분할된 `.001` 파일을 풉니다. 옛 Windows ZIP의 CP949 한글 이름과 macOS ZIP의 풀린 자모를 바로잡습니다.
- **안전:** 조각마다 검사값을 두고, `../` 경로나 밖을 가리키는 링크는 풀지 않습니다.
- **사양에 맞춘 자동 조정:** 코어 수와 남은 메모리를 읽어 스레드 수와 블록 크기를 정합니다.
- **탐색기 메뉴:** 오른쪽 버튼으로 압축하고 풉니다.

## 사용법

```
doozip c 결과.doz 폴더1 파일2 ... [-m fast|normal|max|ultra] [-p 암호] [--split 100M]
doozip x 압축파일 -o 풀폴더 [--dest here|smart|folder] [--existing overwrite|skip|rename|ask]
doozip t 압축파일        # 파일을 쓰지 않고 모두 풀어 검사
doozip l 압축파일        # 목록
```

**압축 방식 (`-m`)**
- `fast`: zstd 3.
- `normal` (기본): zstd 9, 긴 창.
- `max`: LZMA2 9.
- `ultra`: LZMA2 9 extreme, 블록 128MiB. 가장 느립니다.

**풀기**
- `--dest here` (기본): 지정한 폴더에 그대로 풉니다.
- `--dest smart`: 최상위 항목이 하나면 그대로, 여럿이면 압축 파일 이름으로 폴더를 만들어 풉니다.
- `--dest folder`: 늘 압축 파일 이름으로 폴더를 만들되, 안에 같은 이름의 폴더 하나만 있으면 겹치지 않게 합니다.
- `--existing`: 같은 이름의 파일이 있을 때 덮어쓰기, 건너뛰기, 이름 바꾸기(`이름 (2).txt`), 묻기 중에서 고릅니다.

**그 밖에**
- 분할 압축은 `--split 100M`처럼 크기를 줍니다. 풀 때는 `.001`이나 `결과.doz` 어느 쪽을 줘도 됩니다.
- 암호는 `-p` 대신 `DOOZIP_PASSWORD` 환경 변수로 줄 수 있습니다.
- 예전 확장자 `.duz`로 만든 파일도 풉니다.

### 자동 조정

따로 정하지 않으면 코어 수와 남은 메모리를 읽어 스레드 수, 블록 크기, LZMA2 사전 크기를 정합니다. 남은 메모리의 절반을 넘지 않게 잡고, 컨테이너의 메모리 제한과 `taskset` 같은 CPU 제한도 따릅니다. 메모리가 모자라면 LZMA2는 하이퍼스레딩 스레드부터 빼고, 그다음 블록을, 마지막으로 스레드를 줄입니다. 풀 때도 가장 큰 블록이 들어갈 만큼만 스레드를 씁니다.

- `-v`: 감지한 사양과 고른 값을 보여 줍니다.
- `--dry-run`: 압축하지 않고 계획만 보여 줍니다.
- `-T 스레드`, `--block MiB`, `--mem MiB`: 직접 정합니다.

## 설치

`doozip.exe`를 두 번 누르면 탐색기 오른쪽 버튼 메뉴에 등록할지 묻습니다. 명령 창에서는 `doozip --install`, 제거는 `doozip --uninstall`입니다. 관리자 권한은 필요 없습니다.

메뉴에서 압축하기, 옵션 골라 압축하기, 여기에 풀기, 알아서 풀기, 폴더 만들어 풀기, 기본·다른 폴더에 풀기, 검사, 열어 보기를 씁니다. 암호 입력, 같은 이름 처리, 진행 창과 취소가 있습니다. 자세한 내용은 [docs/windows.md](docs/windows.md)에 있습니다.

## 빌드

```
cargo build --release
```

Rust 1.88 이상과 C++ 컴파일러(RAR 풀기용 UnRAR 소스를 함께 빌드)가 필요하고, 결과는 `target\release\doozip.exe` 하나입니다. Windows에서 빌드하는 것을 권장합니다. 다른 OS에서 `--target x86_64-pc-windows-gnu`(mingw-w64)로 교차 빌드할 때는 `unrar_sys` 빌드 스크립트가 빌드하는 OS 기준으로 파일을 고르기 때문에 그대로는 링크되지 않습니다. `.github/workflows/windows.yml`은 푸시할 때마다 Windows에서 빌드하고 시험하며, `v`로 시작하는 태그를 달면 Releases에 `doozip.exe`를 올립니다.

시험: `cargo test`. 압축 형식별 기능 시험 `tests/features.sh`는 bash와 zip, 7z, tar가 있는 환경(WSL 등)에서 돌립니다. RAR·ALZ·EGG 시험 파일은 `tests/data`에 있습니다.

## 형식

`MAGIC | 블록들 | 색인(zstd 19, 암호 시 암호화) | 꼬리(색인 위치·길이)`. 조각은 일반, 실행 파일, 압축되지 않는 파일의 세 흐름으로 나뉘어 각자 블록에 담깁니다. 같은 확장자와 이름끼리 모아 담아 비슷한 파일이 한 블록에 들어가게 합니다. 분할 파일은 이 바이트열을 일정 크기로 자른 것입니다.

## 라이선스

MIT 또는 Apache-2.0 중 원하는 쪽을 골라 쓸 수 있습니다(`MIT OR Apache-2.0`). 전문은 [LICENSE-MIT](LICENSE-MIT)와 [LICENSE-APACHE](LICENSE-APACHE)에 있습니다.

RAR 풀기에 쓰는 RARLAB UnRAR 소스는 MIT/Apache-2.0이 아닌 자체 라이선스(풀기 용도로 무료 사용·배포 가능, RAR 압축기 개발 금지)를 따릅니다. 이 내용과 그 밖의 구성 요소 라이선스는 [THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md)에 있습니다.

따로 밝히지 않는 한, 이 프로젝트에 기여한 코드는 Apache-2.0 정의에 따라 위와 같은 이중 라이선스로 제공되며 추가 조건은 붙지 않습니다.

## 실행 파일

빌드한 실행 파일은 저장소에 넣지 않고 GitHub Releases에 올립니다.
