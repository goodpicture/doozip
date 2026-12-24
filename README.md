# Doozip

중복을 한 번만 저장하고 여러 코어로 압축·해제하는 명령줄 압축 프로그램입니다. Rust로 만들었고 Linux와 Windows용으로 빌드할 수 있습니다. 아직 시제품 단계입니다.

## 기능

- **두 가지 압축 방식:** 빠른 zstd와 압축률이 높은 LZMA2를 블록 단위로 나눠 여러 코어로 처리합니다.
- **파일 간 중복 제거:** 내용 기반 청크(FastCDC, 평균 64KB)를 BLAKE3로 비교해 같은 조각은 한 번만 저장합니다.
- **병렬 풀기:** 블록이 서로 독립이라 풀 때도 여러 코어를 씁니다.
- **실행 파일 필터:** x86 실행 파일(ELF, PE)에 BCJ 변환을 적용합니다. `--no-bcj`로 끌 수 있습니다.
- **무결성 검사:** 청크마다 검사값, 블록마다 zstd/xz 검사값이 있습니다. `t` 명령으로 파일을 쓰지 않고 검사합니다.
- **안전한 풀기:** `../` 경로와 밖을 가리키는 심볼릭 링크는 풀지 않습니다.
- **암호화:** Argon2id + XChaCha20-Poly1305로 내용과 파일 목록을 함께 암호화합니다.
- **사양 자동 조정:** 코어 수와 남은 메모리에 맞춰 스레드 수와 블록 크기를 정합니다.

## 빌드

Rust 1.85 이상이 필요합니다.

```
cargo build --release
```

Windows용은 Linux에서 교차 빌드합니다(mingw-w64 필요).

```
rustup target add x86_64-pc-windows-gnu
cargo build --release --target x86_64-pc-windows-gnu
```

결과 파일은 `doozip`, `doozip.exe`입니다. 빌드한 실행 파일은 저장소에 넣지 않고 GitHub Releases로 배포할 예정입니다.

## 사용법

```
doozip c 결과.doz 폴더1 파일2 ... [-m fast|normal|max|ultra] [-p 암호]
doozip x 결과.doz -o 풀폴더
doozip t 결과.doz        # 파일을 쓰지 않고 모든 청크 검사
doozip l 결과.doz        # 목록
```

확장자는 `.doz`입니다. 이전 이름으로 만든 `.duz` 파일도 풉니다.

- `-m fast`: zstd 3, 블록 8MiB.
- `-m normal` (기본): zstd 9 + 긴 창, 블록 32MiB.
- `-m max`: LZMA2 9, 블록 64MiB.
- `-m ultra`: LZMA2 9 extreme, 블록 128MiB. 가장 느리고 가장 작습니다.
- `-l 수준`: 코덱 수준을 직접 정합니다(zstd 1-22, LZMA2 0-9).
- `--no-dedup`: 중복 제거를 끕니다.
- `-p 암호`: 암호를 겁니다. `DOOZIP_PASSWORD` 환경 변수로도 줄 수 있습니다.

### 사양에 맞춰 자동 조정

따로 정하지 않으면 코어 수와 남은 메모리를 읽어 스레드 수, 블록 크기, LZMA2 사전 크기를 정합니다. 남은 메모리의 절반을 넘지 않게 잡아 다른 프로그램이 계속 돌 수 있게 합니다. Docker 같은 컨테이너의 메모리 제한과 `taskset` 같은 CPU 제한도 따릅니다. 메모리가 모자라면 LZMA2는 하이퍼스레딩 스레드부터 빼고, 그다음 블록을 줄이고, 마지막으로 스레드를 줄입니다. 풀 때도 가장 큰 블록이 들어갈 만큼만 스레드를 씁니다.

- `-v`: 감지한 사양과 고른 값을 보여 줍니다.
- `--dry-run`: 압축하지 않고 계획만 보여 줍니다.
- `-T 스레드`, `--block MiB`, `--mem MiB`: 직접 정합니다.

## 직접 재기

`bench/`에 성능과 메모리 사용량을 재는 스크립트가 있습니다. 결과는 장비, 운영체제, 자료에 따라 크게 달라지므로 쓰려는 환경에서 직접 재 보는 것을 권합니다.

```
bench/make_datasets.sh data                                       # 시험 자료 만들기
THREADS=4 python3 bench/bench.py data target/release/doozip out.json  # 압축·풀기 시간과 크기
python3 bench/memtest.py target/release/doozip data               # 메모리 추정과 실측 비교
```

- `make_datasets.sh`는 Silesia 코퍼스 사본(`CORPORA`), Go 소스 트리(`GOROOT_SRC`)를 씁니다. 경로는 환경 변수로 바꿀 수 있습니다.
- `bench.py`는 같은 자료를 zip, 7z, tar+zstd로도 압축해 함께 기록합니다. 해당 도구가 설치돼 있어야 합니다.

## 형식

`MAGIC | 블록들 | 색인(zstd 19, 암호 시 암호화) | 꼬리(색인 위치·길이)`. 청크는 일반·실행 파일·압축 불가 세 흐름으로 나뉘어 각자 블록에 담깁니다. 같은 확장자와 이름끼리 모아 담아 비슷한 파일이 한 블록에 들어갑니다. 블록 크기는 입력이 작으면 스레드 수만큼 블록이 나오도록 줄어듭니다(설정 값의 1/4까지).

`.doz`는 Doozip 전용 형식이라 다른 압축 프로그램이나 운영체제 기본 압축 기능으로는 열 수 없습니다.

## 한계

- 작은 파일이 아주 많으면 블록을 나누는 손해와 색인 크기 때문에 압축률이 떨어집니다.
- GUI, 탐색기 메뉴, 다른 형식 풀기, 분할 압축, 복구 레코드가 없습니다.
- Windows 실행 파일은 교차 빌드만 했고 Windows에서 충분히 시험하지 않았습니다. 코드 서명도 없습니다.

## 라이선스

MIT 또는 Apache-2.0 중 원하는 쪽을 골라 쓸 수 있습니다(`MIT OR Apache-2.0`). 전문은 [LICENSE-MIT](LICENSE-MIT)와 [LICENSE-APACHE](LICENSE-APACHE)에 있습니다.

따로 밝히지 않는 한, 이 프로젝트에 기여한 코드는 Apache-2.0 정의에 따라 위와 같은 이중 라이선스로 제공되며 추가 조건은 붙지 않습니다.
