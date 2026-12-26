#!/usr/bin/env ruby
# frozen_string_literal: true

# Offline check of the security rules every GitHub workflow here follows.
#   ruby scripts/check-workflow-security.rb [FILE...]    check FILEs (default: every
#       workflow in .github/workflows)
#   ruby scripts/check-workflow-security.rb --self-test  every file in
#       scripts/testdata/workflow-security/bad must break exactly the rule its first
#       line names, every file in good must break none, and every file in error must
#       exit 2 with the message its first line gives (release*.yml is read as a release
#       workflow)
# Exit 0: clean. 1: a rule is broken (or a failed self-test). 2: an error.
#
# Rules:
#   unpinned-action     `uses:` is owner/repo[/path]@<40-hex commit>, or a local ./ path
#   trigger             no pull_request_target, workflow_run or other pull_request_* event
#   boat-runner         a workflow that pull requests trigger names GitHub-hosted runners,
#                       or picks Boat with exactly the BOAT_GUARD expression
#   ubuntu-latest       runners name an Ubuntu version
#   timeout             every job sets timeout-minutes to a number. A job that calls a
#                       reusable workflow cannot, so it fails: this check could not see
#                       the called workflow's runners and caches either
#   permissions         the top-level permissions are exactly `contents: read`
#   release-cache       release*.yml neither reads nor writes a build or Actions cache
#   qemu-digest         release*.yml pins the QEMU image by digest
#   release-secret      in release*.yml, a secret other than GITHUB_TOKEN is used only in a
#                       job whose `environment` is a fixed name
#   builder-digest      every setup-buildx-action pins its builder image by digest, and none
#                       appends more builders
#   cache-write         other workflows write a cache only under MAIN_PUSH
#                       (both cache rules also fail on INPUT_<cache input> in `env:`,
#                       and on an action whose cache inputs were read at another commit)
#   npm-scripts         npm ci and npm install run with --ignore-scripts, and nothing
#                       on the line turns scripts back on
#
# A pull request runs its own copy of the workflows and of this script, so this catches
# mistakes, not a pull request that means harm.
#
# Ruby with its standard library only.

require 'open3'
require 'psych'
require 'rbconfig'

ROOT = File.expand_path('..', __dir__)
FIXTURES = File.join(ROOT, 'scripts/testdata/workflow-security')

RULES = %w[
  unpinned-action trigger boat-runner ubuntu-latest timeout permissions
  release-cache qemu-digest release-secret builder-digest cache-write npm-scripts
].freeze

MAIN_PUSH = "github.event_name == 'push' && github.ref == 'refs/heads/main'"
BOAT_GUARD = "(github.event_name != 'pull_request' || " \
             '(github.event.pull_request.head.repo.full_name == github.repository && ' \
             "github.event.pull_request.user.type != 'Bot'))"

GUARDED_RUNNER = /\A\$\{\{ #{Regexp.escape(BOAT_GUARD)} && 'boat(-[a-z]+)?' \|\| 'ubuntu-24\.04' \}\}\z/.freeze
HOSTED_RUNNER = /\A(ubuntu|macos|windows)-[\w.-]+\z/i.freeze
MATRIX_VALUE = /\A\$\{\{ matrix\.([\w-]+) \}\}\z/.freeze
# For a cache input that is off by default, and for one that is on: an empty value turns
# only the first kind off.
OFF_UNLESS_MAIN_PUSH = /\A\$\{\{ #{Regexp.escape(MAIN_PUSH)}( && '[^']*' \|\| '')? \}\}\z/.freeze
ON_ONLY_FOR_MAIN_PUSH = /\A\$\{\{ #{Regexp.escape(MAIN_PUSH)}( && 'true' \|\| 'false')? \}\}\z/.freeze

# A digest is lower-case.
DIGEST = /@sha256:[0-9a-f]{64}/.freeze
PINNED_BUILDER = /\Aimage=[^\s",]+#{DIGEST}\z/.freeze

# What each action does with a cache. CACHE_INPUTS was read from the action's source at
# `commit`, and pinning another commit fails until it is read again. `default` is the
# input's default and `reads` marks an input that only reads. An action in neither list
# fails, since it may use a cache unasked.
NO_CACHE = %w[
  actions/checkout actions/upload-artifact actions/download-artifact
  docker/login-action docker/metadata-action dtolnay/rust-toolchain
].freeze
CACHE_INPUTS = {
  'actions/setup-node' => {
    commit: '49933ea5288caeca8642d1e84afbd3f7d6820020', # v4.4.0
    inputs: [{ name: 'cache', default: '' }]
  },
  'docker/setup-qemu-action' => {
    commit: '99012661954931238ded8c8b007157a8430204e1', # v4.4.0
    inputs: [{ name: 'cache-image', default: 'true' }]
  },
  'docker/setup-buildx-action' => {
    commit: 'f87e5991a6d7451dcb8d9637bfbc97413f497069', # v4.4.1
    inputs: [{ name: 'cache-binary', default: 'true' }]
  },
  'docker/build-push-action' => {
    commit: 'c3c9e263c25d99ce0380d002d59b67737d91b0dc', # v7.4.0
    inputs: [{ name: 'cache-to', default: '' }, { name: 'cache-from', default: '', reads: true }]
  },
  'swatinem/rust-cache' => {
    commit: 'd1527c8f67ef9af357290475d4af4b0fab8f12e0', # v2.9.3
    inputs: [{ name: 'save-if', default: 'true' }]
  }
}.freeze
# These use the cache whatever their inputs say.
ALWAYS_CACHE = %w[actions/cache swatinem/rust-cache].freeze
# An action reads its input `x` from the variable INPUT_X, which `env:` can set too.
CACHE_VARIABLES = CACHE_INPUTS.values.flat_map { |action| action[:inputs] }.map { |input| "INPUT_#{input[:name].upcase}" }.freeze

# `npm`, options (each with an optional value), then a command that installs.
NPM_INSTALL = /(?<![\w.-])npm(?:\s+-\S+(?:\s+(?!run\b)[^-\s]\S*)?)*\s+(?:ci|clean-install|install|i)(?![\w-])/.freeze
IGNORE_SCRIPTS = /\s--ignore-scripts(?:=true)?(?=\s|\z)/.freeze
# --no-ignore-scripts, or --ignore-scripts with a value other than true. npm also takes
# shortened option names, one dash and any letter case, and the last one wins.
SCRIPTS_BACK_ON = /(?<![\w-])-+(?:(?:no-)+ig|ig[\w-]*(?:=(?!true(?![\w-]))|\s+(?:false|null)(?![\w-])))/i.freeze

# The inside of each `${{ }}`; a `}}` in a quoted string does not end it.
EXPRESSION = /\$\{\{((?:'[^']*'|[^'])*?)\}\}/m.freeze
# A quoted string, or the `secrets` context with the name read from it, if it is a fixed one.
SECRET_USE = /'[^']*'|(?<![\w.-])(secrets)(?![\w-])(?:\s*\.\s*([\w-]+)|\s*\[\s*'([^']*)'\s*\])?/i.freeze

# Reads YAML the way GitHub does: every scalar stays the text that was written. Psych's
# own loader follows YAML 1.1, where the key `on` is `true` and `no` is `false`.
class Loader
  class Error < StandardError; end

  def self.load(text)
    documents = Psych.parse_stream(text).children
    raise Error, "expected one YAML document, found #{documents.size}" unless documents.size == 1

    new.build(documents.first.root)
  rescue Psych::SyntaxError => e
    raise Error, e.message
  end

  def initialize
    @anchors = {}
  end

  def build(node)
    value =
      case node
      when Psych::Nodes::Scalar then scalar(node)
      when Psych::Nodes::Sequence then node.children.map { |child| build(child) }
      when Psych::Nodes::Mapping then mapping(node)
      when Psych::Nodes::Alias
        @anchors.fetch(node.anchor) { raise Error, "unknown alias *#{node.anchor}" }
      end
    @anchors[node.anchor] = value if !node.is_a?(Psych::Nodes::Alias) && node.anchor
    value
  end

  private

  def scalar(node)
    return nil if node.plain && ['', '~', 'null', 'Null', 'NULL'].include?(node.value)

    node.value
  end

  def mapping(node)
    node.children.each_slice(2).each_with_object({}) do |(key_node, value_node), map|
      key = build(key_node)
      line = key_node.start_line + 1
      raise Error, "line #{line}: a key must be text" unless key.is_a?(String)
      # GitHub refuses keys that differ only in case, too.
      raise Error, "line #{line}: `#{key}` is set twice" if map.keys.any? { |other| other.casecmp?(key) }

      map[key] = build(value_node)
    end
  end
end

# The rules one workflow breaks, as [rule, message] pairs.
class Workflow
  attr_reader :findings

  def initialize(path)
    @doc = Loader.load(File.read(path, encoding: 'UTF-8'))
    raise Loader::Error, 'not a workflow: no `on` or `jobs`' unless @doc.is_a?(Hash) && @doc['on'] && hash(@doc['jobs']).any?

    @release = File.basename(path).start_with?('release')
    @findings = []
    check
  end

  private

  def flag(rule, message)
    @findings << [rule, message]
  end

  def hash(value)
    value.is_a?(Hash) ? value : {}
  end

  # An expression may be folded over several lines.
  def text(value)
    value.to_s.gsub(/\s+/, ' ').strip
  end

  # Every scalar in a value.
  def scalars(value)
    case value
    when Hash then value.values.flat_map { |v| scalars(v) }
    when Array then value.flat_map { |v| scalars(v) }
    else [text(value)]
    end
  end

  def check
    on = @doc['on']
    @events = on.is_a?(Hash) ? on.keys : Array(on)
    @events.grep(/\A(pull_request_.+|workflow_run)\z/) { |event| flag('trigger', "`on: #{event}` is not allowed") }
    unless @doc['permissions'] == { 'contents' => 'read' }
      flag('permissions', 'the top-level permissions must be exactly `contents: read`')
    end
    check_env('the workflow', @doc['env'])
    check_secrets('the workflow', @doc.reject { |key, _| key == 'jobs' }) if @release
    @doc['jobs'].each { |id, job| check_job(id, hash(job)) }
  end

  def check_job(id, job)
    unless job['timeout-minutes'].to_s.match?(/\A[1-9]\d*\z/)
      flag('timeout', "job #{id}: timeout-minutes must be set to a number")
    end
    check_runner(id, job)
    check_env("job #{id}", job['env'])
    check_env("job #{id}, container", hash(job['container'])['env'])
    check_secrets("job #{id}", job) if @release && !fixed_environment?(job['environment'])
    check_pin("job #{id}", job['uses']) if job['uses']
    Array(job['steps']).each_with_index do |step, index|
      step = hash(step)
      label = text(step['name'] || step['uses'].to_s[/\A[^@]+/] || step['run'])[0, 60]
      check_step("job #{id}, step #{index + 1} (#{label})", step)
    end
  end

  def check_runner(id, job)
    values = scalars(job['runs-on']) + scalars(job['strategy'])
    if values.any? { |value| value.match?(/ubuntu-latest/i) }
      flag('ubuntu-latest', "job #{id}: name an Ubuntu version instead of ubuntu-latest")
    end
    return unless @events.include?('pull_request')
    return if job['uses'] && !job.key?('runs-on')

    runner = job['runs-on']
    return if runner.is_a?(String) && GUARDED_RUNNER.match?(text(runner))
    return if hosted?(runner, job['strategy'])

    flag('boat-runner', "job #{id}: pull requests trigger this workflow, so runs-on must name a GitHub-hosted " \
                        'runner, or pick Boat as ci.yml does')
  end

  # Whether every label is a GitHub-hosted runner. A runner group, an expression or any
  # other label may turn out to be Boat.
  def hosted?(runner, strategy)
    labels = Array(runner)
    return false if runner.is_a?(Hash) || labels.empty?

    labels.all? do |label|
      next false unless label.is_a?(String)

      key = text(label)[MATRIX_VALUE, 1]
      key ? hosted_matrix?(key, strategy) : HOSTED_RUNNER.match?(text(label))
    end
  end

  # The same for every value the matrix can give `key`, whose case does not matter.
  def hosted_matrix?(key, strategy)
    matrix = hash(hash(strategy)['matrix'])
    include_key = matrix.keys.find { |name| name.casecmp?('include') }
    included = include_key ? matrix[include_key] : []
    return false unless included.is_a?(Array) && included.all?(Hash)

    values = [matrix, *included].flat_map do |entry|
      name = entry.keys.find { |other| other.casecmp?(key) }
      next [] unless name

      # The matrix lists the values; an `include:` entry holds one.
      entry.equal?(matrix) ? Array(entry[name]) : [entry[name]]
    end
    values.any? && values.all? do |value|
      labels = Array(value)
      labels.any? && !value.is_a?(Hash) && labels.all? { |label| label.is_a?(String) && HOSTED_RUNNER.match?(text(label)) }
    end
  end

  # An action reads INPUT_<NAME> from `env:` when `with:` leaves the input out.
  def check_env(where, env)
    hash(env).each_key do |name|
      next unless CACHE_VARIABLES.any? { |variable| variable.casecmp?(name) }

      flag(cache_rule, "#{where}: set the cache input under `with:`, not as #{name} in `env:`")
    end
  end

  # An expression may turn out empty, and the job would then run without an environment.
  def fixed_environment?(environment)
    name = environment.is_a?(Hash) ? environment['name'] : environment
    name.is_a?(String) && !name.strip.empty? && !name.include?('${{')
  end

  def check_secrets(where, value)
    names = secret_uses(value).uniq
    return if names.empty?

    flag('release-secret', "#{where}: use #{names.join(', ')} only in a job with a fixed `environment:`")
  end

  # Every use of a secret but GITHUB_TOKEN in a value, keys included.
  def secret_uses(value)
    case value
    when Hash
      value.flat_map do |key, child|
        next ['`secrets: inherit`'] if key == 'secrets' && text(child) == 'inherit'

        # `if:` is an expression without the braces, too.
        child = "${{ #{child} }}" if key == 'if' && child.is_a?(String) && !child.include?('${{')
        secret_uses(key) + secret_uses(child)
      end
    when Array then value.flat_map { |child| secret_uses(child) }
    else
      value.to_s.scan(EXPRESSION).flat_map do |(expression)|
        uses = expression.scan(SECRET_USE).select(&:first)
        uses.map { |_, name, quoted| name || quoted }.reject { |name| name&.casecmp?('GITHUB_TOKEN') }
            .map { |name| name ? "secrets.#{name}" : 'the whole `secrets` context' }
      end
    end
  end

  def check_step(where, step)
    check_env(where, step['env'])
    npm_installs(step['run']).each do |command|
      flag('npm-scripts', "#{where}: `#{command}` needs --ignore-scripts, with nothing on the line that undoes it")
    end
    return unless step['uses']

    uses = text(step['uses'])
    check_pin(where, uses)
    return if uses.start_with?('./')

    action = uses[/\A[^@]*/].downcase.split('/').first(2).join('/')
    # An action reads its input names in any letter case.
    inputs = hash(step['with']).transform_keys(&:downcase)
    if @release && action == 'docker/setup-qemu-action' && !text(inputs['image']).match?(/#{DIGEST}\z/)
      flag('qemu-digest', "#{where}: pin the QEMU image with `image: ...@sha256:<digest>`")
    end
    check_builder(where, inputs) if action == 'docker/setup-buildx-action'
    check_cache(where, step, uses.downcase, action, inputs)
  end

  def check_builder(where, inputs)
    unless pinned_builder?(inputs['driver-opts'])
      flag('builder-digest', "#{where}: pin the builder with `image=...@sha256:<digest>` on a line of its own in `driver-opts:`")
    end
    return unless inputs.key?('append')

    flag('builder-digest', "#{where}: each builder in `append:` needs a pinned image of its own; add a rule for that here first")
  end

  # The action takes each line as one option and looks for one that starts with `image=`,
  # while Buildx then splits the line at commas. So the image needs a line of its own.
  def pinned_builder?(options)
    images = options.to_s.lines.map(&:strip).grep(/(\A|,)\s*"?image\s*=/i)
    images.any? && images.all? { |image| PINNED_BUILDER.match?(image) }
  end

  def check_pin(where, uses)
    return if text(uses).match?(%r{\A(\./.*|[\w.-]+/[\w.-]+(/[\w./-]+)?@\h{40})\z})

    flag('unpinned-action', "#{where}: pin #{uses} to a full commit")
  end

  def cache_rule
    @release ? 'release-cache' : 'cache-write'
  end

  def check_cache(where, step, uses, action, inputs)
    return if NO_CACHE.include?(action)

    rule = cache_rule
    unless CACHE_INPUTS.key?(action) || ALWAYS_CACHE.include?(action)
      flag(rule, "#{where}: find out whether #{action} uses a cache and add it to this script")
      return
    end
    if @release && ALWAYS_CACHE.include?(action)
      flag(rule, "#{where}: a release must not use the Actions cache")
      return
    end
    known = CACHE_INPUTS[action]
    if known && uses[/@(.*)/, 1] != known[:commit]
      flag(rule, "#{where}: #{action} is pinned to a new commit; read what its inputs do with a cache there, " \
                 'then update CACHE_INPUTS in this script')
      return
    end
    return if !@release && only_on_main_push?(step['if'])

    if action == 'actions/cache'
      flag(rule, "#{where}: needs `if: #{MAIN_PUSH}`") unless uses.start_with?('actions/cache/restore@')
      return
    end
    known[:inputs].each { |input| check_cache_input(where, rule, input, inputs) }
  end

  def check_cache_input(where, rule, input, inputs)
    return if input[:reads] && !@release

    value = text(inputs[input[:name]])
    value = input[:default] if value.empty?
    return if value.empty? || value.casecmp?('false')

    if @release
      flag(rule, "#{where}: a release must not use a cache, so turn off `#{input[:name]}`")
    elsif !(input[:default].empty? ? OFF_UNLESS_MAIN_PUSH : ON_ONLY_FOR_MAIN_PUSH).match?(value)
      flag(rule, "#{where}: `#{input[:name]}` must be off, or on only when #{MAIN_PUSH}")
    end
  end

  def only_on_main_push?(condition)
    text(condition).sub(/\A\$\{\{ (.*) \}\}\z/, '\1') == MAIN_PUSH
  end

  # The commands of a script that install npm packages and may run their scripts. This
  # does not parse the shell, so it leans towards a false alarm: a ` #` may be quoted
  # rather than start a comment, so what follows it still counts as a command but never
  # as proof of --ignore-scripts. Only a line that is all comment is left out, unless it
  # holds a quote, which may end a string.
  def npm_installs(script)
    # A comment ends with its line. Elsewhere an odd number of backslashes joins the next.
    lines = script.to_s.gsub(/^([ \t]*#.*?)\\+$/, '\1').gsub(/(?<!\\)((?:\\\\)*)\\\n/, '\1 ').lines.map(&:chomp)
    lines.reject { |line| line.match?(/\A\s*#[^"';&|()`]*\z/) }.flat_map do |line|
      back_on = SCRIPTS_BACK_ON.match?(unquote(line))
      line.split(/[;&|()`]/).map(&:strip).select do |command|
        # Each one counts: a ` # ... \` may have joined two commands.
        starts = command.enum_for(:scan, NPM_INSTALL).map { Regexp.last_match.begin(0) }
        starts.any? { |start| back_on || !IGNORE_SCRIPTS.match?(npm_options(command[start..])) }
      end
    end
  end

  # What npm surely reads as options: nothing after a `#` or a bare `--`.
  def npm_options(command)
    unquote(command).sub(/\s(#|--(\s|\z)).*/, '')
  end

  def unquote(command)
    command.delete(%q("'\\\\))
  end
end

def workflow_findings(path)
  Workflow.new(path).findings
rescue Loader::Error, SystemCallError => e
  warn "error: #{path}: #{e.message}"
  exit 2
end

def self_test
  wrong = []
  tested = []
  bad = Dir[File.join(FIXTURES, 'bad/*.yml')].sort
  good = Dir[File.join(FIXTURES, 'good/*.yml')].sort
  errors = Dir[File.join(FIXTURES, 'error/*.yml')].sort
  bad.each do |path|
    name = File.basename(path)
    rule = File.open(path, &:readline)[/\A# breaks: ([\w-]+)$/, 1]
    unless RULES.include?(rule)
      wrong << "#{name}: the first line must be `# breaks: <rule>`"
      next
    end
    tested << rule
    broken = workflow_findings(path).map(&:first)
    wrong << "#{name}: should break #{rule} once, broke #{broken.empty? ? 'nothing' : broken.join(', ')}" if broken != [rule]
  end
  good.each do |path|
    workflow_findings(path).each { |rule, message| wrong << "#{File.basename(path)}: should pass, broke #{rule}: #{message}" }
  end
  # In a process of its own: a crash would exit 1, as a broken rule does.
  errors.each do |path|
    expected = File.open(path, &:readline)[/\A# error: (.+)$/, 1]
    output, status = Open3.capture2e(RbConfig.ruby, __FILE__, path)
    next if expected && status.exitstatus == 2 && output == "error: #{path}: #{expected}\n"

    wrong << "#{File.basename(path)}: should exit 2 with `#{expected}`, exited #{status.exitstatus} with: #{output}"
  end
  (RULES - tested).each { |rule| wrong << "no bad fixture for #{rule}" }
  wrong << 'no good fixtures' if good.empty?
  wrong << 'no error fixtures' if errors.empty?
  puts wrong
  puts "workflow-security self-test: #{bad.size} bad, #{good.size} good and #{errors.size} error fixtures, #{wrong.size} wrong"
  exit(wrong.empty? ? 0 : 1)
end

self_test if ARGV == ['--self-test']

files = ARGV
if files.empty?
  files = Dir[File.join(ROOT, '.github/workflows/*.{yml,yaml}')].sort
  # The strictest rules go by this file's name.
  unless files.any? { |path| File.basename(path) == 'release.yml' }
    warn 'error: .github/workflows/release.yml is missing; if it was renamed, update this script'
    exit 2
  end
end
found = files.flat_map do |path|
  shown = path.delete_prefix("#{ROOT}/")
  workflow_findings(path).map { |rule, message| "::error file=#{shown}::[#{rule}] #{message}" }
end
puts found
puts "workflow security: #{files.size} files, #{found.size} problems"
exit(found.empty? ? 0 : 1)
