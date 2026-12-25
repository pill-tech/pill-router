#!/usr/bin/env ruby
# frozen_string_literal: true

# Offline check of the security rules every GitHub workflow here follows.
#   ruby scripts/check-workflow-security.rb [FILE...]    check FILEs (default: every
#       workflow in .github/workflows)
#   ruby scripts/check-workflow-security.rb --self-test  every file in
#       scripts/testdata/workflow-security/bad must break exactly the rule its first
#       line names, and every file in good must break none (release*.yml there is read
#       as a release workflow)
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
#   cache-write         other workflows write a cache only under MAIN_PUSH
#   npm-scripts         npm ci and npm install run with --ignore-scripts
#
# A pull request runs its own copy of the workflows and of this script, so this catches
# mistakes, not a pull request that means harm.
#
# Ruby with its standard library only.

require 'psych'

ROOT = File.expand_path('..', __dir__)
FIXTURES = File.join(ROOT, 'scripts/testdata/workflow-security')

RULES = %w[
  unpinned-action trigger boat-runner ubuntu-latest timeout permissions
  release-cache qemu-digest cache-write npm-scripts
].freeze

MAIN_PUSH = "github.event_name == 'push' && github.ref == 'refs/heads/main'"
BOAT_GUARD = "(github.event_name != 'pull_request' || " \
             '(github.event.pull_request.head.repo.full_name == github.repository && ' \
             "github.event.pull_request.user.type != 'Bot'))"

GUARDED_RUNNER = /\A\$\{\{ #{Regexp.escape(BOAT_GUARD)} && 'boat(-[a-z]+)?' \|\| 'ubuntu-24\.04' \}\}\z/.freeze
HOSTED_RUNNER = /\A(ubuntu|macos|windows)-[\w.-]+\z/i.freeze
MATRIX_VALUE = /\A\$\{\{ matrix\.[\w-]+ \}\}\z/.freeze
MAIN_PUSH_ONLY = /\A\$\{\{ #{Regexp.escape(MAIN_PUSH)}( && '[^']*' \|\| '')? \}\}\z/.freeze

# What each action does with a cache, read from its source at the commit the workflows
# pin; look again when a new major version is pinned. `default` is the input's default
# and `reads` marks an input that only reads. An action in neither list fails, since it
# may use a cache unasked.
NO_CACHE = %w[
  actions/checkout actions/upload-artifact actions/download-artifact
  docker/login-action docker/metadata-action dtolnay/rust-toolchain
].freeze
CACHE_INPUTS = {
  'actions/setup-node' => [{ name: 'cache', default: '' }],
  'docker/setup-qemu-action' => [{ name: 'cache-image', default: 'true' }],
  'docker/setup-buildx-action' => [{ name: 'cache-binary', default: 'true' }],
  'docker/build-push-action' => [{ name: 'cache-to', default: '' }, { name: 'cache-from', default: '', reads: true }],
  'swatinem/rust-cache' => [{ name: 'save-if', default: 'true' }]
}.freeze
# These use the cache whatever their inputs say.
ALWAYS_CACHE = %w[actions/cache swatinem/rust-cache].freeze

# `npm`, options (each with an optional value), then a command that installs.
NPM_INSTALL = /(?<![\w.-])npm(?:\s+-\S+(?:\s+(?!run\b)[^-\s]\S*)?)*\s+(?:ci|clean-install|install|i)(?![\w-])/.freeze
IGNORE_SCRIPTS = /\s--ignore-scripts(?:=true)?(?=\s|["']|\z)(?!\s+false\b)/.freeze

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
      raise Error, "line #{key_node.start_line + 1}: `#{key}` is set twice" if map.key?(key)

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
    @doc['jobs'].each { |id, job| check_job(id, hash(job)) }
  end

  def check_job(id, job)
    unless job['timeout-minutes'].to_s.match?(/\A[1-9]\d*\z/)
      flag('timeout', "job #{id}: timeout-minutes must be set to a number")
    end
    check_runner(id, job)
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
    return unless @events.include?('pull_request') && job['runs-on']

    runner = job['runs-on']
    return if runner.is_a?(String) && GUARDED_RUNNER.match?(text(runner))
    return if hosted?(runner, job['strategy'])

    flag('boat-runner', "job #{id}: pull requests trigger this workflow, so runs-on must name a GitHub-hosted " \
                        'runner, or pick Boat as ci.yml does')
  end

  # A runner group, an expression or any other label may turn out to be Boat.
  def hosted?(runner, strategy)
    return false if runner.is_a?(Hash)

    scalars(runner).all? do |label|
      next true if HOSTED_RUNNER.match?(label)

      MATRIX_VALUE.match?(label) && scalars(strategy).none? { |value| value.match?(/boat|self-hosted|\$\{\{/i) }
    end
  end

  def check_step(where, step)
    npm_installs(step['run']).each do |command|
      flag('npm-scripts', "#{where}: add --ignore-scripts to `#{command}`")
    end
    return unless step['uses']

    uses = text(step['uses'])
    check_pin(where, uses)
    return if uses.start_with?('./')

    action = uses.split('@').first.downcase.split('/').first(2).join('/')
    # An action reads its input names in any letter case.
    inputs = hash(step['with']).transform_keys(&:downcase)
    if @release && action == 'docker/setup-qemu-action' && !text(inputs['image']).match?(/@sha256:\h{64}\z/)
      flag('qemu-digest', "#{where}: pin the QEMU image with `image: ...@sha256:<digest>`")
    end
    check_cache(where, step, uses.downcase, action, inputs)
  end

  def check_pin(where, uses)
    return if text(uses).match?(%r{\A(\./.*|[\w.-]+/[\w.-]+(/[\w./-]+)?@\h{40})\z})

    flag('unpinned-action', "#{where}: pin #{uses} to a full commit")
  end

  def check_cache(where, step, uses, action, inputs)
    return if NO_CACHE.include?(action)

    rule = @release ? 'release-cache' : 'cache-write'
    unless CACHE_INPUTS.key?(action) || ALWAYS_CACHE.include?(action)
      flag(rule, "#{where}: find out whether #{action} uses a cache and add it to this script")
      return
    end
    if @release && ALWAYS_CACHE.include?(action)
      flag(rule, "#{where}: a release must not use the Actions cache")
      return
    end
    return if !@release && only_on_main_push?(step['if'])

    if action == 'actions/cache'
      flag(rule, "#{where}: needs `if: #{MAIN_PUSH}`") unless uses.start_with?('actions/cache/restore@')
      return
    end
    CACHE_INPUTS[action].each { |input| check_cache_input(where, rule, input, inputs) }
  end

  def check_cache_input(where, rule, input, inputs)
    return if input[:reads] && !@release

    value = text(inputs[input[:name]])
    value = input[:default] if value.empty?
    return if value.empty? || value.casecmp?('false')

    if @release
      flag(rule, "#{where}: a release must not use a cache, so turn off `#{input[:name]}`")
    elsif !MAIN_PUSH_ONLY.match?(value)
      flag(rule, "#{where}: `#{input[:name]}` must be off, or on only when #{MAIN_PUSH}")
    end
  end

  def only_on_main_push?(condition)
    text(condition).sub(/\A\$\{\{ (.*) \}\}\z/, '\1') == MAIN_PUSH
  end

  # The commands of a script that install npm packages and may run their scripts.
  def npm_installs(script)
    lines = script.to_s.gsub(/\\\n/, ' ').lines.map { |line| line.sub(/(\A|\s)#.*/, '') }
    commands = lines.flat_map { |line| line.split(/[;&|()`]/) }
    commands.map(&:strip).select { |command| NPM_INSTALL.match?(command) && !IGNORE_SCRIPTS.match?(command) }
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
  (RULES - tested).each { |rule| wrong << "no bad fixture for #{rule}" }
  wrong << 'no good fixtures' if good.empty?
  puts wrong
  puts "workflow-security self-test: #{bad.size} bad and #{good.size} good fixtures, #{wrong.size} wrong"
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
